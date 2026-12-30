//! F18 T2 (S4): Wi-Fi state for the rail's status pill and the Wi-Fi
//! panel — NetworkManager over the SYSTEM bus (zbus, blocking API).
//!
//! Design contract, mirroring the power watcher (`power.rs`) with two
//! corrections the T1 review demanded (do NOT copy power.rs's signal
//! subscription here):
//!
//! - **Narrow match rules only, on their OWN connection.** power.rs
//!   (before 9969e5f) subscribed to ALL system-bus signals on a
//!   bounded queue while making blocking property reads on the same
//!   connection; a full queue blocks zbus's shared socket reader and
//!   deadlocks the very call that would drain it. Here every rule is
//!   narrow — NM's own signals under its path namespace, plus the
//!   bus's NameOwnerChanged pinned to NM's name (a daemon restart must
//!   clear the stale state) — and the iterators live on their OWN
//!   connection while every property read uses a second one: a full
//!   queue can never stall the reads. The connect-attempt wait runs on
//!   a third, per-attempt connection carrying exactly one rule (that
//!   device's StateChanged), subscribed BEFORE the activation runs and
//!   read with a deadline.
//! - **An ended iterator is a disconnect, and stale state dies with
//!   it.** power.rs treated `next() == None` as a clean end; here it is
//!   an error: the watcher clears the UI (`State(None)`) and the
//!   outer loop reconnects with the tray's bounded backoff. A NM
//!   restart self-reports — the daemon's startup signals match the same
//!   sender-scoped rule — so the reconnect re-snapshots the new owner's
//!   truth (the shell never paints optimistic state).
//!
//! The rest is the power.rs shape:
//!
//! - **[`watch`] is a blocking loop on the SYSTEM bus** in its own
//!   `std::thread`: every change arrives as a typed [`WifiEvent`]
//!   through the calloop channel — signal-driven, never polled, no
//!   subprocess per refresh, idle CPU stays ~0.
//! - **Gates are honest**: no NetworkManager → `State(None)` (no
//!   icon); NM present but no Wi-Fi adapter → also `State(None)` (no
//!   controls to show — S4's "no adapter → no Wi-Fi controls").
//! - **Networks deduplicate by SSID bytes** (raw, not the lossy
//!   display): a mesh/repeater's many APs collapse to the strongest
//!   one, carrying signal, security class, and active/saved state.
//! - **Enterprise (802.1X) networks are shown but not connectable**
//!   from the shell: [`Security::Unsupported`] rows carry no press
//!   slot (the panel's own rule).
//! - **Writes are separate**: [`serve_commands`] is a worker thread
//!   owning the [`WifiCommand`] receiver, connecting lazily on the
//!   first command. Connect attempts report their outcome through
//!   `feedback` ([`WifiEvent::Attempt`]): IN_PROGRESS when the attempt
//!   the activation, then the device `StateChanged` truth — success,
//!   wrong password (NM reason `no-secrets`), or another failure —
//!   and a profile the shell just created for a FAILED attempt is
//!   deleted again, so a broken saved profile is never left behind.
//!   Profiles that already existed are never touched.
//! - **Passwords travel only inside the D-Bus message body** to
//!   NetworkManager (which stores them in its profiles). The shell
//!   never logs, traces, line-prints, persists or Debug-prints one:
//!   [`WifiCommand`]'s manual `Debug` masks the secret, and the
//!   worker drops the string right after the call. All D-Bus work
//!   happens off the UI thread.
//!
//! Tests drive the pure helpers plus [`observe_connection`],
//! [`read_wifi_state`], [`serve_with`] and [`wait_activation_on`]
//! against a PRIVATE bus with a fake NetworkManager, so a test run
//! never reads or changes this machine's real network or radio state.

use anyhow::{Context, Result};
use calloop::channel::Sender;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, MessageIterator};
use zbus::blocking::fdo::DBusProxy;
use zbus::message::Type;
use zbus::names::BusName;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

// --- well-known names, paths and interfaces ------------------------------

/// NetworkManager's well-known name (system bus).
pub const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
/// NetworkManager's root object.
pub const NM_PATH: &str = "/org/freedesktop/NetworkManager";
/// NetworkManager's root interface (`DeviceAdded`, `WirelessEnabled`...).
pub const NM_INTERFACE: &str = "org.freedesktop.NetworkManager";
/// The settings manager's object (ListConnections).
pub const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
/// The settings manager's interface (`ListConnections` lives here, on
/// the settings object — NOT on the root interface).
pub const NM_SETTINGS_INTERFACE: &str = "org.freedesktop.NetworkManager.Settings";
/// The generic device interface (DeviceType, State, Disconnect).
pub const DEVICE_INTERFACE: &str = "org.freedesktop.NetworkManager.Device";
/// The Wi-Fi device interface (GetAccessPoints, AccessPointAdded...).
pub const WIRELESS_INTERFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
/// One access point's interface (Ssid, Strength, Flags, WpaFlags...).
pub const AP_INTERFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
/// One active connection's interface (State, Connection).
pub const ACTIVE_INTERFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
/// One saved profile's interface (GetSettings, Delete).
pub const SETTINGS_CONN_INTERFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
/// The standard properties interface every object signals through.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// The bus daemon's own interface (NameOwnerChanged rides it).
pub const DBUS_INTERFACE: &str = "org.freedesktop.DBus";

// --- NM numeric constants -------------------------------------------------

/// NM `Device.DeviceType` for Wi-Fi.
pub const DEVICE_TYPE_WIFI: u32 = 2;
/// NM 802.11 AP flag: privacy (WEP-era bit; without WPA/RSN it is WEP).
pub const AP_FLAG_PRIVACY: u32 = 0x1;
/// NM AP security cap: PSK (WPA/WPA2 personal).
pub const AP_SEC_PSK: u32 = 0x100;
/// NM AP security cap: 802.1X (enterprise) — never connectable here.
pub const AP_SEC_802_1X: u32 = 0x200;
/// NM AP security cap: SAE (WPA3 personal).
pub const AP_SEC_SAE: u32 = 0x400;
/// NM `Connection.Active.State` 2 = activated.
pub const AC_STATE_ACTIVATED: u32 = 2;
/// NM `Connection.Active.State` 4 = deactivated: this attempt's own
/// active connection left the activating state without activating —
/// a confirmed failure of THIS attempt, not of another activation.
pub const AC_STATE_DEACTIVATED: u32 = 4;
/// NM `Device.State` 100 = activated (an attempt's success).
pub const DEVICE_STATE_ACTIVATED: u32 = 100;
/// NM `Device.State` 120 = failed (an attempt's failure).
pub const DEVICE_STATE_FAILED: u32 = 120;
/// NM failure reason 7 = NO_SECRETS (NM took no secrets — refused or
/// missing). The panel words it as "could not connect — check the
/// password": the reason alone cannot prove a wrong password.
pub const REASON_NO_SECRETS: u32 = 7;

// --- state ----------------------------------------------------------------

/// A network's security class, from the AP's advertised capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    /// No WPA/RSN and no privacy bit: connects without a secret.
    Open,
    /// WPA/WPA2 personal: connects with a PSK password.
    Psk,
    /// WPA3 personal (SAE): connects with a password too.
    Sae,
    /// Enterprise 802.1X (or WEP): shown as not connectable from the
    /// shell — connecting needs an agent or credentials the shell does
    /// not handle.
    Unsupported,
}

/// Whether the shell can connect to a network of this class at all
/// (S4: enterprise 802.1X is shown as NOT connectable from the shell).
pub fn connectable(security: Security) -> bool {
    !matches!(security, Security::Unsupported)
}

/// The security class an AP advertises, from its NM capability bits:
/// any 802.1X key-management bit wins (enterprise), then SAE, then PSK,
/// then the bare privacy flag (WEP — also unsupported here), else open.
pub fn security_from_flags(flags: u32, wpa: u32, rsn: u32) -> Security {
    let caps = wpa | rsn;
    if caps & AP_SEC_802_1X != 0 {
        Security::Unsupported
    } else if caps & AP_SEC_SAE != 0 {
        Security::Sae
    } else if caps & AP_SEC_PSK != 0 {
        Security::Psk
    } else if flags & AP_FLAG_PRIVACY != 0 {
        // WEP: privacy without WPA/RSN. Deprecated and not connectable
        // from the shell.
        Security::Unsupported
    } else {
        Security::Open
    }
}

/// The SSID's display string: lossy UTF-8 (NM SSIDs are raw bytes) with
/// trailing NUL padding dropped — the panel shows exactly the bytes'
/// honest rendering, never a guess.
pub fn ssid_string(bytes: &[u8]) -> String {
    let end = bytes.iter().rposition(|byte| *byte != 0).map_or(0, |at| at + 1);
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// One network's signal strength as the drawn bar count (1..=4): the
/// thresholds quarter the 0..=100 scale; an AP that answered has at
/// least one bar.
pub fn signal_bars(strength: u8) -> usize {
    match strength {
        0..=24 => 1,
        25..=49 => 2,
        50..=74 => 3,
        _ => 4,
    }
}

/// One raw AP as read from the bus (pre-deduplication).
#[derive(Clone, Debug, PartialEq)]
pub struct RawAp {
    /// The SSID's raw bytes (the dedup key).
    pub ssid: Vec<u8>,
    /// NM `Strength` 0..=100.
    pub strength: u8,
    /// NM `Flags` (the privacy bit matters here).
    pub flags: u32,
    /// NM `WpaFlags`.
    pub wpa: u32,
    /// NM `RsnFlags`.
    pub rsn: u32,
    /// The AP's object path (the strongest one wins the entry).
    pub path: String,
    /// The Wi-Fi device the AP rides.
    pub device: String,
}

/// One saved profile's SSID binding (`Settings.ListConnections` →
/// `GetSettings`, only the `802-11-wireless` ones).
#[derive(Clone, Debug, PartialEq)]
pub struct SavedNetwork {
    /// The profile's SSID bytes (matched against APs).
    pub ssid: Vec<u8>,
    /// The profile's settings object path (the connect write's target).
    pub path: String,
}

/// One deduplicated network as the panel shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct NetworkEntry {
    /// The SSID's display string (lossy UTF-8 of the raw bytes).
    pub ssid: String,
    /// The SSID's raw bytes (the dedup + connect identity).
    pub ssid_bytes: Vec<u8>,
    /// The strongest AP's NM `Strength` 0..=100.
    pub strength: u8,
    /// The strongest AP's security class.
    pub security: Security,
    /// An activated connection rides this SSID right now.
    pub connected: bool,
    /// A saved profile exists for this SSID.
    pub saved: bool,
    /// The strongest AP's object path (the activate target).
    pub ap: String,
    /// The Wi-Fi device path the AP rides.
    pub device: String,
    /// The saved profile's settings path (`None` when unsaved).
    pub saved_path: Option<String>,
}

/// The Wi-Fi snapshot for the pill and the panel. `None` on the whole
/// state (no NetworkManager, or no Wi-Fi adapter) means "no icon".
#[derive(Clone, Debug, PartialEq)]
pub struct WifiState {
    /// NM `WirelessEnabled` (the radio's master switch).
    pub enabled: bool,
    /// Deduplicated networks, strongest first (ties by SSID bytes).
    pub networks: Vec<NetworkEntry>,
}

/// Collapses raw APs into the panel's entries: one per SSID (raw
/// bytes), the strongest AP's signal and security, saved/active flags
/// from the profile and connection snapshots, strongest first (ties by
/// SSID bytes ascending — deterministic).
pub fn dedup_networks(
    aps: &[RawAp],
    saved: &[SavedNetwork],
    active: &[Vec<u8>],
) -> Vec<NetworkEntry> {
    let mut entries: Vec<NetworkEntry> = Vec::new();
    for ap in aps {
        let security = security_from_flags(ap.flags, ap.wpa, ap.rsn);
        match entries.iter_mut().find(|entry| entry.ssid_bytes == ap.ssid) {
            Some(entry) => {
                // The stronger AP wins the entry's signal, security and
                // activate target; equal strength keeps the first.
                if ap.strength > entry.strength {
                    entry.strength = ap.strength;
                    entry.security = security;
                    entry.ap = ap.path.clone();
                    entry.device = ap.device.clone();
                }
            }
            None => entries.push(NetworkEntry {
                ssid: ssid_string(&ap.ssid),
                ssid_bytes: ap.ssid.clone(),
                strength: ap.strength,
                security,
                connected: active.iter().any(|ssid| *ssid == ap.ssid),
                saved: saved.iter().any(|profile| profile.ssid == ap.ssid),
                ap: ap.path.clone(),
                device: ap.device.clone(),
                saved_path: saved
                    .iter()
                    .find(|profile| profile.ssid == ap.ssid)
                    .map(|profile| profile.path.clone()),
            }),
        }
    }
    entries.sort_by(|a, b| b.strength.cmp(&a.strength).then(a.ssid_bytes.cmp(&b.ssid_bytes)));
    entries
}

/// The connect attempt's phases the panel shows (never optimistic: the
/// worker reports a phase only after NM's own answer or signal).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptPhase {
    /// The connect attempt started; the panel shows Connecting… from
    /// the attempt's first instant (not only once NM answers).
    InProgress,
    /// The attempt's own active connection (or device) reached ACTIVATED.
    Succeeded,
    /// The attempt's deadline passed without a confirmed outcome: NM
    /// may still be converging, so this is NOT a failure verdict and
    /// nothing created by the attempt is cleaned up.
    TimedOut,
    /// The attempt failed; the panel shows the mapped reason.
    Failed(AttemptFailure),
}

/// Why an attempt failed, as the panel words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptFailure {
    /// NM reason `NO_SECRETS` — the secrets were refused or missing.
    /// The panel words it as "could not connect — check the password":
    /// reason 7 alone is not a certain wrong password.
    SecretsRejected,
    /// Anything else: an honest generic failure.
    Other,
}

/// NM device failure reason → the panel's wording. Only the
/// secrets-specific reason (7) reads as refused secrets — worded as
/// "check the password", never claimed as a certain wrong password;
/// every other reason stays a generic failure, never an invented
/// diagnosis.
pub fn failure_from_reason(reason: u32) -> AttemptFailure {
    match reason {
        REASON_NO_SECRETS => AttemptFailure::SecretsRejected,
        _ => AttemptFailure::Other,
    }
}

/// One connect attempt's live feedback for the open panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptState {
    /// The attempted SSID's display string.
    pub ssid: String,
    pub phase: AttemptPhase,
}

/// One Wi-Fi update for the shell state (the tray's typed-event rule).
/// `State(None)` always means "nothing to show" (no NM or no adapter),
/// never "unknown" — and a watcher error clears stale state with it.
#[derive(Clone, Debug, PartialEq)]
pub enum WifiEvent {
    /// The full snapshot; `None` = the pill draws no Wi-Fi icon.
    State(Option<WifiState>),
    /// A connect attempt's phase for the open panel.
    Attempt(AttemptState),
}

/// One user-initiated Wi-Fi action (the audio command rule). The
/// password exists only inside this variant, moves into the D-Bus
/// message body, and drops when the worker's loop iteration ends.
pub enum WifiCommand {
    /// Toggle NM's `WirelessEnabled` (the panel's switch).
    SetEnabled(bool),
    /// Connect: a saved profile activates, an open network activates
    /// with minimal new settings.
    Connect {
        ssid: Vec<u8>,
        ap: String,
        device: String,
        /// The saved profile's settings path, when one exists.
        saved_path: Option<String>,
    },
    /// Connect a secured NEW network with a typed password: the worker
    /// adds a complete profile (PSK inside the D-Bus body) and
    /// activates it; a failed attempt deletes the profile again.
    ConnectWithPassword {
        ssid: Vec<u8>,
        ap: String,
        device: String,
        /// SAE (WPA3) picks the `sae` key management, else `wpa-psk`.
        sae: bool,
        /// The secret. Never logged, never persisted by the shell.
        password: String,
    },
    /// Disconnect the device's current connection.
    Disconnect { device: String },
}

impl std::fmt::Debug for WifiCommand {
    /// Masks the password: a Debug of a command (an accidental log
    /// line, a panic message) must never carry the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WifiCommand::SetEnabled(enabled) => f.debug_tuple("SetEnabled").field(enabled).finish(),
            WifiCommand::Connect { ssid, ap, device, saved_path } => f
                .debug_struct("Connect")
                .field("ssid", &ssid.len())
                .field("ap", ap)
                .field("device", device)
                .field("saved_path", saved_path)
                .finish(),
            WifiCommand::ConnectWithPassword { ssid, ap, device, sae, .. } => f
                .debug_struct("ConnectWithPassword")
                .field("ssid", &ssid.len())
                .field("ap", ap)
                .field("device", device)
                .field("sae", sae)
                .field("password", &"<masked>")
                .finish(),
            WifiCommand::Disconnect { device } => {
                f.debug_struct("Disconnect").field("device", device).finish()
            }
        }
    }
}

// --- signal classification ------------------------------------------------

/// Signal classification, pure so it is unit tested without a bus
/// (the power watcher's rule). The iterator's match rule already
/// restricts to NM's sender under its path namespace, so every match
/// here is a real Wi-Fi-ish event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalKind {
    /// NM's root signals: DeviceAdded/DeviceRemoved (the adapter set
    /// changed — the "no adapter" gate re-decides).
    RootMembership,
    /// A Wi-Fi device's AccessPointAdded/Removed (the scan set changed).
    ApMembership,
    /// A device's StateChanged (activation progress → snapshot).
    DeviceState,
    /// Any PropertiesChanged under NM's namespace (WirelessEnabled,
    /// AP strength, ActiveConnection state...): re-snapshot.
    Properties,
    /// The bus's NameOwnerChanged for NM's name: the daemon left (or
    /// arrived) — the session must end so stale state clears and the
    /// watcher reconnects to the new owner.
    Ownership,
    /// Anything else the shell ignores.
    Other,
}

/// Classifies one signal for the Wi-Fi watcher.
pub fn classify_signal(interface: Option<&str>, member: Option<&str>) -> SignalKind {
    match (interface, member) {
        (Some(NM_INTERFACE), Some("DeviceAdded" | "DeviceRemoved")) => SignalKind::RootMembership,
        (Some(WIRELESS_INTERFACE), Some("AccessPointAdded" | "AccessPointRemoved")) => {
            SignalKind::ApMembership
        }
        (Some(DEVICE_INTERFACE), Some("StateChanged")) => SignalKind::DeviceState,
        (Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")) => SignalKind::Properties,
        (Some(DBUS_INTERFACE), Some("NameOwnerChanged")) => SignalKind::Ownership,
        _ => SignalKind::Other,
    }
}

/// The TWO narrow match rules (the review rule: never a catch-all
/// subscription — the bounded queues must hold only what Wi-Fi reacts
/// to, so the reads on their own connection cannot starve):
///
/// - NM's own signals under NM's path namespace, and
/// - the bus's NameOwnerChanged pinned to NM's name (`arg0`), so an NM
///   restart — a lost or handed-off bus name — clears the stale state
///   and reconnects instead of leaving a frozen icon.
fn signal_rules() -> Result<Vec<MatchRule<'static>>> {
    Ok(vec![
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(NM_SERVICE)
            .expect("a well-known sender name")
            .path_namespace(NM_PATH)
            .expect("a valid path namespace")
            .build(),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS_INTERFACE)
            .expect("a well-known sender name")
            .interface(DBUS_INTERFACE)
            .expect("a valid interface")
            .member("NameOwnerChanged")
            .expect("a valid member")
            .arg(0, NM_SERVICE)
            .context("pin the ownership rule to NetworkManager's name")?
            .build(),
    ])
}

/// Bounded exponential reconnect backoff (the tray's rule).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Backoff {
    current: Duration,
    min: Duration,
    max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(Duration::from_millis(250), Duration::from_secs(8))
    }
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        let max = max.max(min);
        Self { current: min, min, max }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.current;
        self.current = delay.saturating_mul(2).min(self.max);
        delay
    }
}

/// `true` when a name currently has an owner on the bus; anything
/// ambiguous reads as absent (honest gates, never optimistic ones).
fn has_owner(dbus: &DBusProxy<'_>, name: &str) -> bool {
    let Ok(bus_name) = BusName::try_from(name) else {
        return false;
    };
    dbus.name_has_owner(bus_name).unwrap_or(false)
}

/// The watcher entry point (the tray's shape): blocking loop with the
/// bounded backoff, meant for its own thread. Every session end that
/// is not a dropped receiver first CLEARS the stale state
/// (`State(None)`) — a dead watcher must never leave a frozen icon —
/// then reconnects. Returns when the event receiver is dropped.
pub fn watch(events: Sender<WifiEvent>) -> Result<()> {
    let mut backoff = Backoff::default();
    let mut last_error: Option<String> = None;
    loop {
        match watch_once(&events) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let text = format!("{err:#}");
                if last_error.as_deref() != Some(text.as_str()) {
                    eprintln!("oh-shell wifi: {text}");
                    last_error = Some(text);
                }
                // Review rule: stale state never survives an error.
                // Best effort: a dead channel ends the watcher for real.
                if events.send(WifiEvent::State(None)).is_err() {
                    return Ok(());
                }
            }
        }
        std::thread::sleep(backoff.next_delay());
    }
}

fn watch_once(events: &Sender<WifiEvent>) -> Result<()> {
    // Two connections per session: the narrow-rule iterators' bounded
    // queues live on their own connection, so a full queue can never
    // stall the socket reader a blocking property read is waiting on
    // (the power watcher's 9969e5f fix, mirrored here).
    let signals = Connection::system().context("connect to the system bus")?;
    let reads = Connection::system().context("connect to the system bus (reads)")?;
    let stop = AtomicBool::new(false);
    observe_connection(&signals, &reads, events, &stop).map(|_| ())
}

/// Run one connected session: subscribe the narrow rule, snapshot,
/// then follow NM's signals until the bus closes (an ERROR — the
/// caller clears and reconnects), the receiver drops (`Ok(false)`) or
/// the stop flag flips. Split from [`watch_once`] so tests drive it
/// against a private bus.
pub fn observe_connection(
    signals: &Connection,
    reads: &Connection,
    events: &Sender<WifiEvent>,
    stop: &AtomicBool,
) -> Result<bool> {
    // Subscribe first, snapshot second: nothing can be missed between
    // the initial read and the signal stream (the tray's rule). One
    // iterator per narrow rule, each forwarding into one shared queue
    // — a blocking `next()` per iterator would let one quiet rule
    // hide another rule's message forever.
    let (forward_tx, forward_rx) = std::sync::mpsc::channel::<zbus::Message>();
    for rule in signal_rules().context("build the NetworkManager match rules")? {
        let mut iterator = MessageIterator::for_match_rule(rule, signals, Some(128))
            .context("subscribe to NetworkManager signals")?;
        let tx = forward_tx.clone();
        std::thread::spawn(move || {
            for message in iterator {
                match message {
                    Ok(message) => {
                        if tx.send(message).is_err() {
                            return; // the session's receiver is gone
                        }
                    }
                    Err(_) => return, // the stream broke: reconnect-worthy
                }
            }
        });
    }
    drop(forward_tx);

    let dbus = DBusProxy::new(reads).context("create org.freedesktop.DBus proxy")?;
    let mut alive = true;

    // Initial snapshot: absent NM is a state (None), not a failure —
    // a desktop without NetworkManager draws no icon (S4's gate).
    alive &= send_snapshot(reads, &dbus, events)?;

    while !stop.load(Ordering::Relaxed) {
        // The forwarders end only when every iterator died (the bus
        // closed): a disconnect, not a clean end — surface it so the
        // caller clears and reconnects.
        let Ok(message) = forward_rx.recv() else {
            return Err(anyhow::anyhow!("the NetworkManager signal stream ended"));
        };
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        match classify_signal(interface, member) {
            // NM lost (or gained) its bus name: everything this
            // session showed belongs to a daemon that may be gone —
            // end the session so the caller clears and reconnects
            // (the reconnect re-snapshots the new owner's truth).
            SignalKind::Ownership => {
                return Err(anyhow::anyhow!("NetworkManager left the bus"));
            }
            SignalKind::Other => continue,
            SignalKind::RootMembership
            | SignalKind::ApMembership
            | SignalKind::DeviceState
            | SignalKind::Properties => {}
        }
        // One snapshot per event, between drained queue steps. The
        // reads run on their own connection: the iterators' queues can
        // never stall them.
        match read_wifi_state(reads) {
            Ok(state) => {
                alive &= send(events, WifiEvent::State(state));
            }
            Err(err) => {
                // NM died mid-read (or the bus broke): report absence,
                // then end the session so the caller reconnects.
                eprintln!("oh-shell wifi: snapshot failed: {err:#}");
                send(events, WifiEvent::State(None));
                return Err(err);
            }
        }
        if !alive {
            break;
        }
    }
    Ok(alive)
}

/// `true` when the receiver still lives (the tray's send rule).
fn send(events: &Sender<WifiEvent>, event: WifiEvent) -> bool {
    events.send(event).is_ok()
}

/// The snapshot send: absent NM → `State(None)` (S4's service gate).
fn send_snapshot(
    connection: &Connection,
    dbus: &DBusProxy<'_>,
    events: &Sender<WifiEvent>,
) -> Result<bool> {
    let state = if !has_owner(dbus, NM_SERVICE) {
        None
    } else {
        match read_wifi_state(connection) {
            Ok(state) => state,
            Err(err) => {
                eprintln!("oh-shell wifi: cannot read the Wi-Fi state: {err:#}");
                None
            }
        }
    };
    Ok(send(events, WifiEvent::State(state)))
}

// --- snapshot reads -------------------------------------------------------

/// One object's `GetAll` — the only read shape the watcher uses.
fn get_all_properties(
    connection: &Connection,
    service: &str,
    path: &str,
    interface: &str,
) -> Result<std::collections::HashMap<String, OwnedValue>> {
    let reply = connection.call_method(
        Some(service),
        path,
        Some(PROPERTIES_INTERFACE),
        "GetAll",
        &(interface,),
    )?;
    Ok(reply.body().deserialize()?)
}

/// One variant-wrapped property value unwrapped one level (the crate's
/// dynamic-type rule, the power watcher's `unwrap_variant`).
fn unwrap_variant<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
    match value {
        Value::Value(inner) => inner.as_ref(),
        other => other,
    }
}

/// The raw SSID bytes out of a property value (`ay`). `None` on any
/// other shape — a half-answered AP is skipped, never guessed.
fn bytes_from_value(value: &Value<'_>) -> Option<Vec<u8>> {
    match unwrap_variant(value) {
        Value::Array(array) => {
            // An `ay` array's elements downcast to u8; anything else
            // (wrong element type, empty/non-array shape) is None.
            if array.element_signature() != &zbus::zvariant::Signature::U8 {
                return None;
            }
            let mut bytes = Vec::with_capacity(array.len());
            for element in array.iter() {
                bytes.push(element.downcast_ref::<u8>().ok()?);
            }
            Some(bytes)
        }
        _ => None,
    }
}

/// The SSID bytes of one saved profile's settings dict
/// (`802-11-wireless.ssid`), `None` for non-Wi-Fi profiles.
fn ssid_bytes_of_settings(
    settings: &std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>,
) -> Option<Vec<u8>> {
    let wireless = settings.get("802-11-wireless")?;
    let ssid = wireless.get("ssid")?;
    bytes_from_value(&ssid.deref())
}

/// One `ao` method reply's object paths, read defensively: a
/// half-answered call contributes nothing instead of failing the
/// whole snapshot.
fn paths_from_reply(reply: &zbus::message::Message) -> Option<Vec<String>> {
    let body = reply.body();
    let paths: Vec<OwnedObjectPath> = body.deserialize().ok()?;
    Some(paths.iter().map(|path| path.to_string()).collect())
}

/// The live snapshot (S4). `Ok(None)` = no Wi-Fi adapter (NM's device
/// list carries no Wi-Fi device — no controls to show); `Err` = the
/// read failed (the caller reports absence and reconnects).
pub fn read_wifi_state(connection: &Connection) -> Result<Option<WifiState>> {
    let props = get_all_properties(connection, NM_SERVICE, NM_PATH, NM_INTERFACE)?;
    let Some(Value::Bool(enabled)) = props.get("WirelessEnabled").map(|value| value.deref())
    else {
        return Ok(None);
    };
    let enabled = *enabled;
    let Some(devices_value) = props.get("Devices") else {
        return Ok(None);
    };
    let Value::Array(devices) = unwrap_variant(devices_value) else {
        return Ok(None);
    };
    let mut wifi_devices: Vec<String> = Vec::new();
    for device in devices.iter() {
        let Value::ObjectPath(path) = unwrap_variant(device) else {
            continue;
        };
        let path = path.to_string();
        let Ok(device_props) = get_all_properties(connection, NM_SERVICE, &path, DEVICE_INTERFACE)
        else {
            continue; // a device that vanished mid-read is skipped
        };
        let Some(Value::U32(kind)) = device_props.get("DeviceType").map(|value| value.deref())
        else {
            continue;
        };
        if *kind == DEVICE_TYPE_WIFI {
            wifi_devices.push(path);
        }
    }
    if wifi_devices.is_empty() {
        return Ok(None);
    }

    // The APs of every Wi-Fi device, as raw rows for the dedup.
    let mut aps: Vec<RawAp> = Vec::new();
    for device in &wifi_devices {
        let Ok(reply) = connection.call_method(
            Some(NM_SERVICE),
            device.as_str(),
            Some(WIRELESS_INTERFACE),
            "GetAccessPoints",
            &(),
        ) else {
            continue;
        };
        let Some(paths) = paths_from_reply(&reply) else {
            continue;
        };
        for ap_path in paths {
            let Ok(ap_props) = get_all_properties(connection, NM_SERVICE, &ap_path, AP_INTERFACE)
            else {
                continue;
            };
            let prop = |name: &str| ap_props.get(name).map(|value| value.deref());
            let Some(ssid) = prop("Ssid").and_then(bytes_from_value) else {
                continue;
            };
            let strength = prop("Strength").and_then(|value| value.downcast_ref::<u8>().ok());
            let flags = prop("Flags").and_then(|value| value.downcast_ref::<u32>().ok());
            let wpa = prop("WpaFlags").and_then(|value| value.downcast_ref::<u32>().ok());
            let rsn = prop("RsnFlags").and_then(|value| value.downcast_ref::<u32>().ok());
            if let (Some(strength), Some(flags), Some(wpa), Some(rsn)) = (strength, flags, wpa, rsn)
            {
                aps.push(RawAp {
                    ssid,
                    strength,
                    flags,
                    wpa,
                    rsn,
                    path: ap_path,
                    device: device.clone(),
                });
            }
        }
    }

    // Saved profiles: SSID → settings path (secretless read —
    // GetSettings without a secrets request omits secrets).
    let reply = connection.call_method(
        Some(NM_SERVICE),
        NM_SETTINGS_PATH,
        Some(NM_SETTINGS_INTERFACE),
        "ListConnections",
        &(),
    )?;;
    let Some(connection_paths) = paths_from_reply(&reply) else {
        return Ok(None);
    };
    let mut saved: Vec<SavedNetwork> = Vec::new();
    for path in connection_paths {
        let Ok(reply) = connection.call_method(
            Some(NM_SERVICE),
            path.as_str(),
            Some(SETTINGS_CONN_INTERFACE),
            "GetSettings",
            &(),
        ) else {
            continue; // a profile deleted mid-read is skipped
        };
        let Ok(settings) = reply
            .body()
            .deserialize::<std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>>(
            )
        else {
            continue;
        };
        if let Some(ssid) = ssid_bytes_of_settings(&settings) {
            saved.push(SavedNetwork { ssid, path });
        }
    }

    // Activated connections: the SSIDs that are connected right now.
    let mut active: Vec<Vec<u8>> = Vec::new();
    if let Some(acs_value) = props.get("ActiveConnections") {
        if let Value::Array(acs) = unwrap_variant(acs_value) {
            for ac in acs.iter() {
                let Value::ObjectPath(ac_path) = unwrap_variant(ac) else {
                    continue;
                };
                let ac_path = ac_path.to_string();
                let Ok(ac_props) =
                    get_all_properties(connection, NM_SERVICE, &ac_path, ACTIVE_INTERFACE)
                else {
                    continue;
                };
                let Some(Value::U32(state)) = ac_props.get("State").map(|value| value.deref())
                else {
                    continue;
                };
                if *state != AC_STATE_ACTIVATED {
                    continue;
                }
                let Some(Value::ObjectPath(settings_path)) =
                    ac_props.get("Connection").map(|value| value.deref())
                else {
                    continue;
                };
                let Ok(reply) = connection.call_method(
                    Some(NM_SERVICE),
                    settings_path.to_string().as_str(),
                    Some(SETTINGS_CONN_INTERFACE),
                    "GetSettings",
                    &(),
                ) else {
                    continue;
                };
                let Ok(settings) = reply
                    .body()
                    .deserialize::<std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>>(
                    )
                else {
                    continue;
                };
                if let Some(ssid) = ssid_bytes_of_settings(&settings) {
                    active.push(ssid);
                }
            }
        }
    }

    Ok(Some(WifiState { enabled, networks: dedup_networks(&aps, &saved, &active) }))
}

// --- writes (the worker) --------------------------------------------------

/// The write half's worker (the power command pattern): receives
/// commands until the sender drops, applying each one to the system
/// bus on a lazily-opened connection. Connect attempts report their
/// outcome through `feedback` ([`WifiEvent::Attempt`]); every other
/// write converges through NM's own signals. Failures are logged
/// (never the password) and dropped — the UI state always converges
/// through NM's truth, never an optimistic write.
pub fn serve_commands(
    commands: std::sync::mpsc::Receiver<WifiCommand>,
    feedback: Sender<WifiEvent>,
) {
    serve_with(
        || Connection::system().map_err(Into::into),
        commands,
        feedback,
    );
}

/// The worker's loop with every bus connection built by `connect` —
/// the seam that keeps tests off the machine's real system bus.
fn serve_with(
    connect: impl Fn() -> Result<Connection>,
    commands: std::sync::mpsc::Receiver<WifiCommand>,
    feedback: Sender<WifiEvent>,
) {
    let mut bus: Option<Connection> = None;
    while let Ok(command) = commands.recv() {
        if bus.is_none() {
            match connect() {
                Ok(connection) => bus = Some(connection),
                Err(err) => {
                    eprintln!("oh-shell wifi: cannot connect to the system bus: {err:#}");
                    continue;
                }
            }
        }
        let Some(connection) = bus.as_ref() else {
            unreachable!("the connection is set above on success")
        };
        // Connect arms carry the SSID for attempt feedback; the other
        // writes report through NM's own echo (no attempt feedback).
        let (ssid_feedback, outcome) = match command {
            WifiCommand::SetEnabled(enabled) => (
                None,
                set_wireless_enabled(connection, enabled)
                    .map_err(|err| format!("cannot toggle Wi-Fi: {err:#}"))
                    .map(|_| None),
            ),
            WifiCommand::Connect { ssid, ap, device, saved_path } => {
                // The listener subscribes BEFORE the activation runs
                // and the wait is deadline-bounded: no outcome can
                // ever leave later commands queued forever. The panel
                // shows InProgress from the attempt's first instant.
                let _ = feedback.send(WifiEvent::Attempt(AttemptState {
                    ssid: ssid_string(&ssid),
                    phase: AttemptPhase::InProgress,
                }));
                let owner = nm_owner(connection);
                let (outcome, phase) = observed_attempt(
                    &connect,
                    &device,
                    ATTEMPT_DEADLINE,
                    || match connect_network(connection, &ssid, &ap, &device, saved_path.as_deref()) {
                        // This attempt's own ActiveConnection — the
                        // correlation anchor for its outcome signals.
                        Ok((created, active)) => {
                            let active_for_wait = active.clone();
                            (Ok((created, active)), Some(active_for_wait))
                        }
                        Err(err) => (Err(err), None),
                    },
                );
                let outcome = outcome
                    .map_err(|err| format!("cannot connect: {err:#}"))
                    .and_then(|(created, _active)| {
                        // A FAILED attempt deletes the profile THIS
                        // attempt created — only on a CONFIRMED failure
                        // (never on a timeout or an unobserved wait) and
                        // only while NM's bus owner is unchanged (a
                        // restart materializing another profile at the
                        // same path must never be deleted on this
                        // attempt's cleanup).
                        if matches!(phase, Some(AttemptPhase::Failed(_))) {
                            match (created, owner == nm_owner(connection)) {
                                (Some(created), true) => {
                                    delete_created_profile(connection, &created, &ssid)
                                }
                                (Some(_), false) => eprintln!(
                                    "oh-shell wifi: skipping the failed profile cleanup — NetworkManager's bus owner changed across the attempt"
                                ),
                                (None, _) => {} // a saved profile: never deleted here
                            }
                        }
                        Ok(phase)
                    });
                (Some(ssid_string(&ssid)), outcome)
            }
            WifiCommand::ConnectWithPassword { ssid, ap, device, sae, password } => {
                // The password's only copies: this command variant and
                // the D-Bus message body NM received. Both die with
                // this match arm; nothing outlives the attempt. The
                // panel shows InProgress from the attempt's first
                // instant (before the activation call runs).
                let _ = feedback.send(WifiEvent::Attempt(AttemptState {
                    ssid: ssid_string(&ssid),
                    phase: AttemptPhase::InProgress,
                }));
                let owner = nm_owner(connection);
                let (outcome, phase) = observed_attempt(
                    &connect,
                    &device,
                    ATTEMPT_DEADLINE,
                    || {
                        match connect_with_password(connection, &ssid, &ap, &device, sae, &password)
                        {
                            // The FIRST path is the profile this attempt
                            // created (the only one its cleanup may
                            // delete); the SECOND is the correlation
                            // anchor for the outcome signals.
                            Ok((created, active)) => {
                            let active_for_wait = active.clone();
                            (Ok((created, active)), Some(active_for_wait))
                        }
                            Err(err) => (Err(err), None),
                        }
                    },
                );
                let outcome = outcome
                    .map_err(|err| format!("cannot connect: {err:#}"))
                    .and_then(|(created, _active)| {
                        // A FAILED attempt deletes the profile THIS
                        // attempt created — guarded by an SSID re-read
                        // (a reused object path must never be deleted),
                        // by NM's owner staying put, and by the verdict
                        // being CONFIRMED: a timeout or an unobserved
                        // wait deletes nothing.
                        if matches!(phase, Some(AttemptPhase::Failed(_))) {
                            if owner == nm_owner(connection) {
                                delete_created_profile(connection, &created, &ssid);
                            } else {
                                eprintln!(
                                    "oh-shell wifi: skipping the failed profile cleanup — NetworkManager's bus owner changed across the attempt"
                                );
                            }
                        }
                        Ok(phase)
                    });
                (Some(ssid_string(&ssid)), outcome)
            }
            WifiCommand::Disconnect { device } => (
                None,
                disconnect_device(connection, &device)
                    .map_err(|err| format!("cannot disconnect: {err:#}"))
                    .map(|_| None),
            ),
        };
        match outcome {
            Ok(Some(phase)) => {
                let _ = feedback.send(WifiEvent::Attempt(AttemptState {
                    ssid: ssid_feedback.unwrap_or_default(),
                    phase,
                }));
            }
            Ok(None) => {}
            Err(text) => {
                eprintln!("oh-shell wifi: {text}");
                // A synchronous refusal (NM rejected the call) must
                // still reach the user who pressed connect.
                if let Some(ssid) = ssid_feedback {
                    let _ = feedback.send(WifiEvent::Attempt(AttemptState {
                        ssid,
                        phase: AttemptPhase::Failed(AttemptFailure::Other),
                    }));
                }
            }
        }
    }
}

/// One connect attempt's deadline: long enough for a full activation
/// (association + DHCP), short enough that a stalled attempt can
/// never block the worker's later commands forever.
const ATTEMPT_DEADLINE: Duration = Duration::from_secs(45);

/// The StateChanged rule for one device's activation wait: NM's own
/// signal, this interface and member, this object path — nothing else
/// can reach the wait's queue.
fn state_changed_rule(device: &str) -> MatchRule<'static> {
    MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(NM_SERVICE)
        .expect("a well-known sender name")
        .interface(DEVICE_INTERFACE)
        .expect("a valid interface")
        .member("StateChanged")
        .expect("a valid member")
        .path(device.to_string())
        .expect("a valid object path")
        .build()
}

/// The correlation rule for THIS attempt's ActiveConnection: NM's own
/// signal, `org.freedesktop.NetworkManager.Connection.Active` and its
/// `StateChanged`, on the exact object path the activation reply
/// returned — another activation's signals can never reach this
/// attempt's queue.
fn active_state_changed_rule(active: &str) -> MatchRule<'static> {
    MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(NM_SERVICE)
        .expect("a well-known sender name")
        .interface(ACTIVE_INTERFACE)
        .expect("a valid interface")
        .member("StateChanged")
        .expect("a valid member")
        .path(active.to_string())
        .expect("a valid object path")
        .build()
}

/// NM's bus owner (its unique name) at one instant, or `None` when the
/// bus cannot answer. Two reads that disagree mean NM restarted between
/// them: an attempt's cleanup must not run across that boundary.
fn nm_owner(connection: &Connection) -> Option<String> {
    connection
        .call_method(
            Some(DBUS_INTERFACE),
            "/org/freedesktop/DBus",
            Some(DBUS_INTERFACE),
            "GetNameOwner",
            &(NM_SERVICE,),
        )
        .ok()
        .and_then(|reply| reply.body().deserialize::<String>().ok())
}

/// One observed connect attempt: the device listener's narrow rule is
/// subscribed BEFORE `activate` runs — a signal that races the
/// activation call can never be missed — and the attempt's own
/// ActiveConnection rule rides the path the activation reply returned.
/// The outcome is read with a deadline so the worker always returns to
/// its queue.
///
/// Returns the activation's own outcome and the observed phase. A
/// `None` phase means the attempt ran UNOBSERVED (the listener could
/// not be built or died, or the activation was refused synchronously):
/// no verdict — callers must not treat that as success or failure, and
/// must not clean up on it (NM's snapshot still converges the row
/// state). `TimedOut` is observed but UNCONFIRMED: it is no failure
/// verdict either, and cleans up nothing.
fn observed_attempt<T>(
    connect: &dyn Fn() -> Result<Connection>,
    device: &str,
    deadline: Duration,
    activate: impl FnOnce() -> (Result<T>, Option<String>),
) -> (Result<T>, Option<AttemptPhase>) {
    // Subscribe first: building the iterator installs the rule.
    let listener = connect().ok().and_then(|connection| {
        MessageIterator::for_match_rule(state_changed_rule(device), &connection, Some(8))
            .ok()
            .map(|signals| (connection, signals))
    });
    let (outcome, active) = activate();
    // A synchronous activation error is already the verdict: NM refused
    // the call, no activation exists, waiting the deadline would only
    // delay the user's answer. Unobserved (no phase), nothing cleaned up.
    if outcome.is_err() {
        if let Some((connection, _signals)) = listener {
            let _ = connection.close();
        }
        return (outcome, None);
    }
    let Some((connection, signals)) = listener else {
        return (outcome, None);
    };
    // The correlation listener rides the path the activation reply
    // returned (it can only exist after the call): this attempt's own
    // ActiveConnection speaks for itself, not for the device in general.
    let active_signals = active
        .as_deref()
        .and_then(|path| MessageIterator::for_match_rule(active_state_changed_rule(path), &connection, Some(8)).ok());
    // The iterators own handles to the listener connection and block in
    // `next()`, so reader threads forward into a channel the wait can
    // poll with a deadline.
    let (forward_tx, forward_rx) = std::sync::mpsc::channel();
    let device_tx = forward_tx.clone();
    std::thread::spawn(move || {
        for message in signals {
            if device_tx.send(message).is_err() {
                return; // the wait is over
            }
        }
    });
    if let Some(active_signals) = active_signals {
        std::thread::spawn(move || {
            for message in active_signals {
                if forward_tx.send(message).is_err() {
                    return; // the wait is over
                }
            }
        });
    }
    // Distinguish the two installed signal shapes by their body width:
    // Device.StateChanged(new, old, reason) is THREE u32s;
    // Connection.Active.StateChanged(state, reason) is TWO.
    enum Verdict {
        Done,
        Confirmed(AttemptPhase),
    }
    let mut phase = None;
    let end = Instant::now() + deadline;
    loop {
        let verdict = match forward_rx.recv_timeout(end.saturating_duration_since(Instant::now()))
        {
            Ok(Ok(message)) => {
                if let Ok((state, _old_state, reason)) =
                    message.body().deserialize::<(u32, u32, u32)>()
                {
                    // Device.StateChanged — this attempt's device.
                    match state {
                        DEVICE_STATE_ACTIVATED => Verdict::Confirmed(AttemptPhase::Succeeded),
                        DEVICE_STATE_FAILED => {
                            Verdict::Confirmed(AttemptPhase::Failed(failure_from_reason(reason)))
                        }
                        _ => Verdict::Done, // preparing, config, need_auth...
                    }
                } else if let Ok((state, reason)) = message.body().deserialize::<(u32, u32)>() {
                    // Connection.Active.StateChanged — THIS attempt's
                    // own active connection: the correlation anchor.
                    match state {
                        AC_STATE_ACTIVATED => Verdict::Confirmed(AttemptPhase::Succeeded),
                        AC_STATE_DEACTIVATED => {
                            // The AC reason enum is not the device's; no
                            // secrets wording from it — the generic
                            // honest failure. The device rule still maps
                            // reason 7 when it arrives first.
                            let _ = reason;
                            Verdict::Confirmed(AttemptPhase::Failed(AttemptFailure::Other))
                        }
                        _ => Verdict::Done, // activating, deactivating...
                    }
                } else {
                    Verdict::Done // a shape the installed introspection does not describe
                }
            }
            // A listener died (NM gone, bus broke): unobserved, no
            // verdict, nothing to clean up.
            Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Verdict::Done,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // The activation outlived the deadline: NOT a verdict —
                // NM may still be converging, so nothing is claimed and
                // nothing is cleaned up (the row state still converges
                // through NM's snapshot).
                Verdict::Confirmed(AttemptPhase::TimedOut)
            }
        };
        match verdict {
            Verdict::Done => continue,
            Verdict::Confirmed(confirmed) => {
                phase = Some(confirmed);
                break;
            }
        }
    }
    // Close the listener's socket: the reader threads' iterators end
    // and the threads exit (no thread parked per attempt).
    let _ = connection.close();
    (outcome, phase)
}

/// Toggles NM's master radio switch through the standard Properties
/// interface; NM's echo repaints the pill (never optimistic UI).
pub fn set_wireless_enabled(connection: &Connection, enabled: bool) -> Result<()> {
    connection
        .call_method(
            Some(NM_SERVICE),
            NM_PATH,
            Some(PROPERTIES_INTERFACE),
            "Set",
            &(NM_INTERFACE, "WirelessEnabled", Value::from(enabled)),
        )
        .context("set WirelessEnabled")?;
    Ok(())
}

/// Connects: a saved profile by its settings path, an open NEW network
/// with minimal added settings (no secrets involved). Returns the
/// profile THIS attempt created (none for a saved profile) and the
/// active-connection path NM reports — the outcome's correlation
/// anchor.
pub fn connect_network(
    connection: &Connection,
    ssid: &[u8],
    ap: &str,
    device: &str,
    saved_path: Option<&str>,
) -> Result<(Option<String>, String)> {
    match saved_path {
        Some(profile) => {
            let reply = connection.call_method(
                Some(NM_SERVICE),
                NM_PATH,
                Some(NM_INTERFACE),
                "ActivateConnection",
                &(
                    ObjectPath::try_from(profile.to_string()).context("saved profile path")?,
                    ObjectPath::try_from(device.to_string()).context("device path")?,
                    ObjectPath::try_from(ap.to_string()).context("AP path")?,
                ),
            )?;
            Ok((None, active_connection_of(reply)?))
        }
        None => {
            // Open NEW network: connection + wireless settings only.
            let mut connection_settings: std::collections::HashMap<&'static str, Value> =
                std::collections::HashMap::new();
            connection_settings.insert("type", Value::from("802-11-wireless"));
            let mut wireless: std::collections::HashMap<&'static str, Value> =
                std::collections::HashMap::new();
            wireless.insert("ssid", Value::from(ssid.to_vec()));
            wireless.insert("mode", Value::from("infrastructure"));
            let settings = settings_dict(connection_settings, wireless, None);
            let reply = connection.call_method(
                Some(NM_SERVICE),
                NM_PATH,
                Some(NM_INTERFACE),
                "AddAndActivateConnection",
                &(
                    settings,
                    ObjectPath::try_from(device.to_string()).context("device path")?,
                    ObjectPath::try_from(ap.to_string()).context("AP path")?,
                ),
            )?;
            // The installed introspection: the reply is TWO object
            // paths — (created profile, active connection). The
            // activation rides the second; the first is the only
            // profile this attempt's cleanup may delete.
            let (created, active) = add_and_activate_reply(reply)?;
            Ok((Some(created), active))
        }
    }
}

/// Connects a secured NEW network with a typed password: the profile
/// (complete, PSK inside) is added and activated in one call. Returns
/// the settings path NM created for it and the active-connection path:
/// a confirmed failed attempt may delete the first; the second anchors
/// the outcome's signals. The password lives in the message body only.
pub fn connect_with_password(
    connection: &Connection,
    ssid: &[u8],
    ap: &str,
    device: &str,
    sae: bool,
    password: &str,
) -> Result<(String, String)> {
    let mut connection_settings: std::collections::HashMap<&'static str, Value> =
        std::collections::HashMap::new();
    connection_settings.insert("type", Value::from("802-11-wireless"));
    let mut wireless: std::collections::HashMap<&'static str, Value> =
        std::collections::HashMap::new();
    wireless.insert("ssid", Value::from(ssid.to_vec()));
    wireless.insert("mode", Value::from("infrastructure"));
    let mut security: std::collections::HashMap<&'static str, Value> =
        std::collections::HashMap::new();
    security.insert("key-mgmt", Value::from(if sae { "sae" } else { "wpa-psk" }));
    security.insert("psk", Value::from(password.to_string()));
    let settings = settings_dict(connection_settings, wireless, Some(security));
    let reply = connection.call_method(
        Some(NM_SERVICE),
        NM_PATH,
        Some(NM_INTERFACE),
        "AddAndActivateConnection",
        &(
            settings,
            ObjectPath::try_from(device.to_string()).context("device path")?,
            ObjectPath::try_from(ap.to_string()).context("AP path")?,
        ),
    )?;
    // The installed introspection: the reply is (created profile,
    // active connection). The FIRST path IS the profile NM just
    // materialized — the one a confirmed failed attempt may delete;
    // the SECOND anchors this attempt's outcome signals.
    add_and_activate_reply(reply)
}

/// The `(o connection, o active_connection)` reply of
/// AddAndActivateConnection — the installed introspection's TWO out
/// args, decoded as the tuple it is (a single-path decode can never
/// match a real NM reply).
fn add_and_activate_reply(reply: zbus::message::Message) -> Result<(String, String)> {
    let (created, active): (OwnedObjectPath, OwnedObjectPath) = reply.body().deserialize()?;
    Ok((created.to_string(), active.to_string()))
}

/// The `a{sa{sv}}` AddAndActivateConnection settings body.
fn settings_dict(
    connection: std::collections::HashMap<&'static str, Value<'static>>,
    wireless: std::collections::HashMap<&'static str, Value<'static>>,
    security: Option<std::collections::HashMap<&'static str, Value<'static>>>,
) -> std::collections::HashMap<String, std::collections::HashMap<String, Value<'static>>> {
    fn owned(
        map: std::collections::HashMap<&'static str, Value<'static>>,
    ) -> std::collections::HashMap<String, Value<'static>> {
        map.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
    }
    let mut settings: std::collections::HashMap<String, std::collections::HashMap<String, Value>> =
        std::collections::HashMap::new();
    settings.insert("connection".to_string(), owned(connection));
    settings.insert("802-11-wireless".to_string(), owned(wireless));
    if let Some(security) = security {
        settings.insert("802-11-wireless-security".to_string(), owned(security));
    }
    settings
}

/// The active-connection path out of an ActivateConnection reply.
fn active_connection_of(reply: zbus::message::Message) -> Result<String> {
    let path: OwnedObjectPath = reply.body().deserialize()?;
    Ok(path.to_string())
}

/// Deletes one NM profile, best effort (a failed cleanup is logged,
/// never fatal — the profile list converges on the next snapshot).
fn delete_connection_quietly(connection: &Connection, settings_path: &str) {
    if let Err(err) = connection.call_method(
        Some(NM_SERVICE),
        settings_path,
        Some(SETTINGS_CONN_INTERFACE),
        "Delete",
        &(),
    ) {
        eprintln!("oh-shell wifi: cannot delete the failed profile: {err:#}");
    }
}

/// Deletes the profile a FAILED attempt created — but only after
/// re-reading it and matching THIS attempt's SSID: a reused object
/// path (an NM restart materializing another profile at the same
/// path) must never be deleted on this attempt's cleanup.
fn delete_created_profile(connection: &Connection, settings_path: &str, ssid: &[u8]) {
    let ours = connection
        .call_method(
            Some(NM_SERVICE),
            settings_path,
            Some(SETTINGS_CONN_INTERFACE),
            "GetSettings",
            &(),
        )
        .ok()
        .and_then(|reply| {
            reply
                .body()
                .deserialize::<
                    std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>,
                >()
                .ok()
        })
        .and_then(|settings| ssid_bytes_of_settings(&settings))
        .is_some_and(|bytes| bytes == ssid);
    if !ours {
        eprintln!(
            "oh-shell wifi: skipping the failed profile cleanup — the path no longer holds this attempt's SSID"
        );
        return;
    }
    delete_connection_quietly(connection, settings_path);
}

/// Disconnects one device (NM deactivates its connection; the echo
/// repaints the panel).
pub fn disconnect_device(connection: &Connection, device: &str) -> Result<()> {
    connection
        .call_method(
            Some(NM_SERVICE),
            device,
            Some(DEVICE_INTERFACE),
            "Disconnect",
            &(),
        )
        .context("Disconnect")?;
    Ok(())
}

// (tests appended in the GREEN step alongside the implementations)
#[cfg(test)]
mod tests;
