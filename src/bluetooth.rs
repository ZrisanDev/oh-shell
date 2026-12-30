//! F18 T3 (S5): Bluetooth state for the rail's status pill and the
//! Bluetooth panel — BlueZ over the SYSTEM bus (zbus, blocking API),
//! mirroring the Wi-Fi watcher ([`crate::wifi`]) with every review
//! lesson applied from the start:
//!
//! - **Real BlueZ shapes**: the snapshot reads the documented
//!   ObjectManager (`org.freedesktop.DBus.ObjectManager.GetManagedObjects`
//!   at path `/`) and filters `org.bluez.Adapter1` / `org.bluez.Device1`
//!   objects; devices ride their parent adapter's path. (This machine
//!   has no Bluetooth adapter — `/sys/class/bluetooth` is absent and
//!   bluetoothd never starts — so the fake shapes are pinned by tests
//!   and the live check rides T4 on the laptop.)
//! - **Narrow match rules on their OWN connection**, property reads on
//!   a second one: BlueZ's ObjectManager signals, BlueZ's
//!   PropertiesChanged under `/org/bluez`, and the bus's
//!   NameOwnerChanged pinned to `org.bluez` (`arg0`) — nothing else.
//!   An ended iterator or a lost name ends the session, the watcher
//!   clears the stale state (`State(None)`) and reconnects.
//! - **Method waits have deadlines**: Pair/Connect are synchronous
//!   BlueZ calls whose replies are the CONFIRMED verdict; zbus bounds
//!   every method call by its own deadline, so a stalled daemon can
//!   never block the worker's later commands forever. A deadline
//!   without a verdict is reported as `TimedOut` — never a failure
//!   verdict, and no pairing is ever removed on a timeout or an
//!   unconfirmed failure (the shell never calls RemoveDevice at all).
//! - **Devices are identified by object path + address**; the display
//!   label (Alias, falling back to Name) is decoration only.
//! - **The pairing agent never accepts anything**: a NoInputNoOutput
//!   agent is exported on the worker's connection and registered
//!   (`RegisterAgent` + `RequestDefaultAgent`) so incoming pairing
//!   requests route to it. Every request-shaped method (pin code,
//!   passkey, confirmation, authorization, service authorization)
//!   returns an error — pairing "Just Works" devices succeeds; devices
//!   that need a PIN/passkey fail the pairing, and the panel words it
//!   as not supported from the shell. Nothing is ever auto-accepted.
//! - **Writes are separate** ([`serve_commands`], the Wi-Fi worker's
//!   shape); failures log and the UI converges through BlueZ's own
//!   signals — never optimistic state. Scan (StartDiscovery) runs only
//!   while the panel is open: the wiring sends Start/StopScan on the
//!   panel's open/close, and the adapter's `Discovering` property
//!   echoes through the snapshot. All D-Bus work is off the UI thread.
//!
//! Tests drive the pure helpers plus [`observe_connection`],
//! [`read_bluetooth_state`] and [`serve_with`] against a PRIVATE bus
//! with a fake BlueZ, so a test run never touches this machine's real
//! radio (which does not even exist here).

use anyhow::{Context, Result};
use calloop::channel::Sender;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use zbus::blocking::{Connection, MessageIterator};
use zbus::blocking::fdo::DBusProxy;
use zbus::message::Type;
use zbus::names::{BusName, WellKnownName};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

// --- well-known names, paths and interfaces ------------------------------

/// BlueZ's well-known name (system bus).
pub const BLUEZ_SERVICE: &str = "org.bluez";
/// BlueZ's ObjectManager root (`GetManagedObjects` lives at `/`).
pub const BLUEZ_ROOT: &str = "/";
/// The adapter interface (`Powered`, `Discovering`, `StartDiscovery`,
/// `RegisterAgent`...).
pub const ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
/// The device interface (`Connect`, `Disconnect`, `Pair`, `Paired`,
/// `Connected`, `Address`, `Alias`...).
pub const DEVICE_INTERFACE: &str = "org.bluez.Device1";
/// The ObjectManager interface the snapshot reads.
pub const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";
/// The agent interface the shell exports.
pub const AGENT_INTERFACE: &str = "org.bluez.Agent1";
/// The shell agent's object path (unique names, no collisions).
pub const AGENT_PATH: &str = "/org/oh_shell/bluetooth/agent";
/// The daemon-wide agent manager (agents register THERE, at
/// `/org/bluez` — the adapter's interface has no agent methods).
pub const AGENT_MANAGER_INTERFACE: &str = "org.bluez.AgentManager1";
/// The AgentManager1 object path.
pub const AGENT_MANAGER_PATH: &str = "/org/bluez";
/// The agent capability: no display, no keyboard — BlueZ only pairs
/// "Just Works" SSP devices through it; anything needing a PIN or a
/// passkey fails with our rejection.
pub const AGENT_CAPABILITY: &str = "NoInputNoOutput";
/// The standard properties interface every object signals through.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// The bus daemon's own interface (NameOwnerChanged rides it).
pub const DBUS_INTERFACE: &str = "org.freedesktop.DBus";

/// Hard ceiling on ONE method call. zbus's own default is NONE: a
/// wedged daemon would hang the caller forever. The worker's and the
/// watcher's connections adopt it; Connect/Pair additionally run OFF
/// the command loop, so a stalled call never blocks StopDiscovery or
/// any later command.
const METHOD_DEADLINE: Duration = Duration::from_secs(30);
/// The watcher's tighter ceiling: a snapshot read answering after 10s
/// is already stale — surface the failure and reconnect instead.
const WATCHER_METHOD_DEADLINE: Duration = Duration::from_secs(10);

/// The system bus with a method deadline (zbus's default is none).
fn connect_system(deadline: Duration) -> Result<Connection> {
    zbus::blocking::connection::Builder::system()?
        .method_timeout(deadline)
        .build()
        .map_err(Into::into)
}

/// The watched services that are D-Bus-activatable (L13): bluez ships
/// a standard activation entry (`/usr/share/dbus-1/system-services/
/// org.bluez.service`), so bluetoothd can be installed yet INACTIVE —
/// and a session that only ever asked `NameHasOwner` never started it,
/// so the Bluetooth icon never appeared on such a machine. Asking the
/// bus to start it once per session is safe on adapterless machines
/// too: bluetoothd runs fine without a radio (it just owns `org.bluez`
/// with no adapters), and S5's adapter gate already draws no icon then.
/// NetworkManager is deliberately NOT activated: its watcher leaves NM
/// alone by design.
const ACTIVATABLE_SERVICES: &[&str] = &[BLUEZ_SERVICE];

/// The activation calls' deadline (same ceiling as the watcher's reads:
/// a wedged activation delays the session once, by at most this, and a
/// daemon that comes up later still lands through `NameOwnerChanged` —
/// no retry loop is needed for that).
const ACTIVATION_DEADLINE: Duration = WATCHER_METHOD_DEADLINE;

// --- state ----------------------------------------------------------------

/// One Bluetooth device as the panel shows it. `path` + `address` are
/// the identity; `label` is display-only (never a command's key).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceEntry {
    /// The device's object path (the command target).
    pub path: String,
    /// The device's MAC address (the stable identity).
    pub address: String,
    /// The display label: the adapter's `Alias`, falling back to
    /// `Name`, then to the address (never invented).
    pub label: String,
    /// BlueZ `Paired`.
    pub paired: bool,
    /// BlueZ `Connected`.
    pub connected: bool,
}

/// The Bluetooth snapshot for the pill and the panel. `None` on the
/// whole state (no BlueZ, or no adapter) means "no icon".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtState {
    /// The first adapter's `Powered` (the panel's switch).
    pub powered: bool,
    /// The first adapter's `Discovering` (the scan runs only while the
    /// panel is open; the echo is BlueZ's truth, not a local flag).
    pub discovering: bool,
    /// Devices riding that adapter, sorted by address (deterministic).
    pub devices: Vec<DeviceEntry>,
}

/// One row press's decision, pure so tests pin it: connected →
/// disconnect, paired (not connected) → connect, unpaired → pair.
/// Identity is the object path; the address rides along for logs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowAction {
    Disconnect { path: String, address: String },
    Connect { path: String, address: String },
    Pair { path: String, address: String },
    Nothing,
}

/// Decides one device row's press from BlueZ's own flags.
pub fn row_action(device: &DeviceEntry) -> RowAction {
    let path = device.path.clone();
    let address = device.address.clone();
    if device.connected {
        RowAction::Disconnect { path, address }
    } else if device.paired {
        RowAction::Connect { path, address }
    } else {
        RowAction::Pair { path, address }
    }
}

/// The device's display label: `Alias`, else `Name`, else the
/// address. Missing shapes stay honest (the address always exists on
/// a real device; a half-answered device is skipped by the snapshot).
pub fn device_label(alias: Option<&str>, name: Option<&str>, address: &str) -> String {
    let alias = alias.map(str::trim).filter(|s| !s.is_empty());
    let name = name.map(str::trim).filter(|s| !s.is_empty());
    alias.or(name).unwrap_or(address).to_string()
}

/// Sorts devices by address then path (deterministic row order).
pub fn sort_devices(devices: &mut [DeviceEntry]) {
    devices.sort_by(|a, b| a.address.cmp(&b.address).then(a.path.cmp(&b.path)));
}

/// A connect/pair attempt's phases (never optimistic: the worker
/// reports a phase only after BlueZ's own answer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptPhase {
    /// The attempt started; the panel shows it from the first instant.
    InProgress,
    /// BlueZ's method reply confirmed success.
    Succeeded,
    /// The method call's deadline passed without a verdict: BlueZ may
    /// still be converging — NOT a failure, nothing is cleaned up.
    TimedOut,
    /// The attempt failed; the panel shows the mapped wording.
    Failed(AttemptFailure),
}

/// Why an attempt failed, as the panel words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptFailure {
    /// The pairing ended in an authentication rejection/cancellation:
    /// for this shell (NoInputNoOutput) the usual cause is a device
    /// that needs a PIN or passkey the shell cannot enter.
    PairingUnsupported,
    /// Anything else: an honest generic failure.
    Other,
}

/// BlueZ error name → the panel's wording. Only the authentication
/// shapes read as "this device needs an entry the shell cannot do";
/// everything else stays a generic failure, never an invented
/// diagnosis.
pub fn failure_from_error_name(name: Option<&str>) -> AttemptFailure {
    match name {
        Some("org.bluez.Error.AuthenticationFailed")
        | Some("org.bluez.Error.AuthenticationRejected")
        | Some("org.bluez.Error.AuthenticationCanceled")
        | Some("org.bluez.Error.Rejected")
        | Some("org.bluez.Error.Canceled") => AttemptFailure::PairingUnsupported,
        _ => AttemptFailure::Other,
    }
}

/// One attempt's live feedback for the open panel. `label` is
/// display-only; `address` is the identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptState {
    pub label: String,
    pub address: String,
    pub phase: AttemptPhase,
}

/// One Bluetooth update for the shell state (the typed-event rule).
/// `State(None)` always means "nothing to show" (no BlueZ or no
/// adapter), never "unknown" — and a watcher error clears stale state
/// with it.
#[derive(Clone, Debug, PartialEq)]
pub enum BtEvent {
    /// The full snapshot; `None` = the pill draws no Bluetooth icon.
    State(Option<BtState>),
    /// A connect/pair attempt's phase for the open panel.
    Attempt(AttemptState),
}

/// One user-initiated Bluetooth action. Identity is the device's
/// object path (+ address for logs); labels never command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BtCommand {
    /// Toggle the adapter's `Powered` (the panel's switch).
    SetPowered(bool),
    /// StartDiscovery (the panel opened).
    StartScan,
    /// StopDiscovery (the panel closed).
    StopScan,
    /// `Device1.Connect` on this object path.
    Connect { path: String, address: String },
    /// `Device1.Disconnect` on this object path.
    Disconnect { path: String, address: String },
    /// `Device1.Pair` on this object path (the agent governs the
    /// exchange; PIN/passkey devices fail with our rejection).
    Pair { path: String, address: String },
}

// --- signal classification ------------------------------------------------

/// Signal classification, pure so it is unit tested without a bus
/// (the Wi-Fi watcher's rule). The iterators' match rules already
/// restrict to BlueZ's sender (plus the pinned NameOwnerChanged), so
/// every match here is a real Bluetooth-ish event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalKind {
    /// The ObjectManager's InterfacesAdded/InterfacesRemoved: the
    /// device/adapter set changed — re-snapshot.
    Membership,
    /// Any PropertiesChanged under `/org/bluez` (Powered,
    /// Discovering, Paired, Connected...): re-snapshot.
    Properties,
    /// The bus's NameOwnerChanged for BlueZ's name: the daemon left
    /// (or arrived) — end the session so stale state clears and the
    /// watcher reconnects.
    Ownership,
    /// Anything else the shell ignores.
    Other,
}

/// Classifies one signal for the Bluetooth watcher.
pub fn classify_signal(interface: Option<&str>, member: Option<&str>) -> SignalKind {
    match (interface, member) {
        (Some(OBJECT_MANAGER_INTERFACE), Some("InterfacesAdded" | "InterfacesRemoved")) => {
            SignalKind::Membership
        }
        (Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")) => SignalKind::Properties,
        (Some(DBUS_INTERFACE), Some("NameOwnerChanged")) => SignalKind::Ownership,
        _ => SignalKind::Other,
    }
}

/// The THREE narrow match rules (the review rule: never a catch-all
/// subscription — the bounded queues must hold only what Bluetooth
/// reacts to, so the reads on their own connection cannot starve):
///
/// - BlueZ's ObjectManager signals (devices/adapter membership, at
///   the root path — interface-scoped, not path-scoped),
/// - BlueZ's PropertiesChanged under its path namespace, and
/// - the bus's NameOwnerChanged pinned to BlueZ's name (`arg0`), so a
///   daemon restart clears the stale state and reconnects.
fn signal_rules() -> Result<Vec<MatchRule<'static>>> {
    Ok(vec![
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BLUEZ_SERVICE)
            .expect("a well-known sender name")
            .interface(OBJECT_MANAGER_INTERFACE)
            .expect("a valid interface")
            .build(),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BLUEZ_SERVICE)
            .expect("a well-known sender name")
            .path_namespace("/org/bluez")
            .expect("a valid path namespace")
            .interface(PROPERTIES_INTERFACE)
            .expect("a valid interface")
            .build(),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS_INTERFACE)
            .expect("a well-known sender name")
            .interface(DBUS_INTERFACE)
            .expect("a valid interface")
            .member("NameOwnerChanged")
            .expect("a valid member")
            .arg(0, BLUEZ_SERVICE)
            .context("pin the ownership rule to BlueZ's name")?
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

/// Asks the bus (`org.freedesktop.DBus.StartServiceByName`) to start
/// BlueZ, ONCE per watcher session, before the first snapshot — on the
/// watcher thread, never the UI thread. Every failure is silent by
/// design: not installed (`ServiceUnknown`), masked or wedged past the
/// deadline, already running — all stay a plain absence (`None` → no
/// icon). No retry loop: the next session (the bounded-backoff
/// reconnect) asks again, once.
fn activate_services<F>(connect: F)
where
    F: Fn() -> Result<Connection>,
{
    let Ok(connection) = connect() else {
        return; // no bus at all: the session's snapshot answers absence
    };
    let Ok(dbus) = DBusProxy::new(&connection) else {
        return;
    };
    for name in ACTIVATABLE_SERVICES {
        let Ok(bus_name) = WellKnownName::try_from(*name) else {
            continue;
        };
        // The reply (started vs already running) does not matter: the
        // snapshot below reads the live ownership state either way.
        let _ = dbus.start_service_by_name(bus_name, 0);
    }
}

/// The watcher entry point (the Wi-Fi watcher's shape): blocking loop
/// with the bounded backoff, meant for its own thread. Every session
/// end that is not a dropped receiver first CLEARS the stale state —
/// a dead watcher must never leave a frozen icon. Returns when the
/// event receiver is dropped.
pub fn watch(events: Sender<BtEvent>) -> Result<()> {
    let mut backoff = Backoff::default();
    let mut last_error: Option<String> = None;
    loop {
        match watch_once(&events) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let text = format!("{err:#}");
                if last_error.as_deref() != Some(text.as_str()) {
                    eprintln!("oh-shell bluetooth: {text}");
                    last_error = Some(text);
                }
                if events.send(BtEvent::State(None)).is_err() {
                    return Ok(()); // a dead channel ends the watcher
                }
            }
        }
        std::thread::sleep(backoff.next_delay());
    }
}

fn watch_once(events: &Sender<BtEvent>) -> Result<()> {
    // Two connections per session: the narrow-rule iterators' bounded
    // queues live on their own connection so a full queue can never
    // stall the socket reader a blocking property read waits on.
    let signals = connect_system(WATCHER_METHOD_DEADLINE)
        .context("connect to the system bus")?;
    let reads = connect_system(WATCHER_METHOD_DEADLINE)
        .context("connect to the system bus (reads)")?;
    let stop = AtomicBool::new(false);
    observe_connection(&signals, &reads, events, &stop).map(|_| ())
}

/// Run one connected session: subscribe the narrow rules, snapshot,
/// then follow BlueZ's signals until the bus closes (an ERROR — the
/// caller clears and reconnects), the receiver drops (`Ok(false)`) or
/// the stop flag flips. Split from [`watch_once`] so tests drive it
/// against a private bus.
pub fn observe_connection(
    signals: &Connection,
    reads: &Connection,
    events: &Sender<BtEvent>,
    stop: &AtomicBool,
) -> Result<bool> {
    observe_connection_with_activation(signals, reads, events, stop, || {
        connect_system(ACTIVATION_DEADLINE)
    })
}

/// [`observe_connection`] with the activation phase caller-supplied —
/// the seam that keeps tests off the machine's real system bus.
pub(crate) fn observe_connection_with_activation<F>(
    signals: &Connection,
    reads: &Connection,
    events: &Sender<BtEvent>,
    stop: &AtomicBool,
    activate: F,
) -> Result<bool>
where
    F: Fn() -> Result<Connection>,
{
    // L13: installed-but-inactive bluetoothd never appeared — the
    // session answered `has_owner` without ever asking the bus to
    // start it. Ask once, before the first snapshot; every failure
    // stays an honest absence (`activate_services` is silent).
    activate_services(activate);
    // Subscribe first, snapshot second: nothing is missed between the
    // initial read and the signal stream (the tray's rule). One
    // iterator per rule, each forwarding into one shared queue — a
    // blocking next() per iterator would let one quiet rule hide
    // another rule's message forever.
    let (forward_tx, forward_rx) = std::sync::mpsc::channel::<zbus::Message>();
    for rule in signal_rules().context("build the BlueZ match rules")? {
        let mut iterator =
        MessageIterator::for_match_rule(rule, signals, Some(128))
            .context("subscribe to BlueZ signals")?;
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

    // Initial snapshot: absent BlueZ is a state (None), not a failure
    // — a desktop without bluetoothd draws no icon (S5's gate).
    alive &= send_snapshot(reads, &dbus, events)?;

    while !stop.load(Ordering::Relaxed) {
        // The forwarders end only when every iterator died (the bus
        // closed): a disconnect, not a clean end — surface it so the
        // caller clears and reconnects.
        let Ok(message) = forward_rx.recv() else {
            return Err(anyhow::anyhow!("the BlueZ signal stream ended"));
        };
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        match classify_signal(interface, member) {
            // BlueZ lost (or gained) its bus name: everything this
            // session showed belongs to a daemon that may be gone —
            // end the session so the caller clears and reconnects.
            SignalKind::Ownership => {
                return Err(anyhow::anyhow!("BlueZ left the bus"));
            }
            SignalKind::Other => continue,
            SignalKind::Membership | SignalKind::Properties => {}
        }
        match read_bluetooth_state(reads) {
            Ok(state) => {
                alive &= send(events, BtEvent::State(state));
            }
            Err(err) => {
                eprintln!("oh-shell bluetooth: snapshot failed: {err:#}");
                send(events, BtEvent::State(None));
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
fn send(events: &Sender<BtEvent>, event: BtEvent) -> bool {
    events.send(event).is_ok()
}

/// The snapshot send: absent BlueZ → `State(None)` (S5's gate).
fn send_snapshot(connection: &Connection, dbus: &DBusProxy<'_>, events: &Sender<BtEvent>) -> Result<bool> {
    let state = if !has_owner(dbus, BLUEZ_SERVICE) {
        None
    } else {
        match read_bluetooth_state(connection) {
            Ok(state) => state,
            Err(err) => {
                eprintln!("oh-shell bluetooth: cannot read the Bluetooth state: {err:#}");
                None
            }
        }
    };
    Ok(send(events, BtEvent::State(state)))
}

// --- snapshot reads -------------------------------------------------------

/// The ObjectManager's `GetManagedObjects` reply: object path →
/// interface → property name → value.
type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

/// The live snapshot (S5). `Ok(None)` = no adapter (BlueZ up but no
/// radio — no controls to show); `Err` = the read failed (the caller
/// reports absence and reconnects). Read-only over the documented
/// ObjectManager shape; never touches radio state.
pub fn read_bluetooth_state(connection: &Connection) -> Result<Option<BtState>> {
    let reply = connection.call_method(
        Some(BLUEZ_SERVICE),
        BLUEZ_ROOT,
        Some(OBJECT_MANAGER_INTERFACE),
        "GetManagedObjects",
        &(),
    )?;
    let objects: ManagedObjects = reply.body().deserialize()?;
    // The first adapter (sorted for determinism); no adapter → no icon.
    let mut adapters: Vec<(String, &std::collections::HashMap<String, OwnedValue>)> = objects
        .iter()
        .filter_map(|(path, interfaces)| {
            interfaces.get(ADAPTER_INTERFACE).map(|adapter| (path.to_string(), adapter))
        })
        .collect();
    adapters.sort_by(|a, b| a.0.cmp(&b.0));
    let Some((adapter_path, adapter)) = adapters.first() else {
        return Ok(None);
    };
    let flag = |name: &str| match adapter.get(name).map(|value| value.deref()) {
        Some(Value::Bool(value)) => *value,
        _ => false,
    };
    let prefix = format!("{adapter_path}/");
    let mut devices: Vec<DeviceEntry> = Vec::new();
    for (path, interfaces) in &objects {
        let Some(device) = interfaces.get(DEVICE_INTERFACE) else {
            continue;
        };
        let path = path.to_string();
        // Devices ride their parent adapter's path namespace; devices
        // of OTHER adapters are not this pill's rows.
        if !path.starts_with(&prefix) {
            continue;
        }
        let prop_string = |name: &str| match device.get(name).map(|value| value.deref()) {
            Some(Value::Str(value)) => Some(value.to_string()),
            _ => None,
        };
        // Identity first: no address → a half-answered device, skipped
        // (never guessed).
        let Some(address) = prop_string("Address") else {
            continue;
        };
        let label = device_label(
            prop_string("Alias").as_deref(),
            prop_string("Name").as_deref(),
            &address,
        );
        let prop_bool = |name: &str| match device.get(name).map(|value| value.deref()) {
            Some(Value::Bool(value)) => *value,
            _ => false,
        };
        devices.push(DeviceEntry {
            path,
            address,
            label,
            paired: prop_bool("Paired"),
            connected: prop_bool("Connected"),
        });
    }
    sort_devices(&mut devices);
    Ok(Some(BtState {
        powered: flag("Powered"),
        discovering: flag("Discovering"),
        devices,
    }))
}

// --- the pairing agent ----------------------------------------------------

/// The agent's refusal shape (BlueZ's Agent contract: the request
/// methods answer `org.bluez.Error.Rejected` or `Canceled` — never a
/// generic `org.freedesktop.DBus.Error.Failed`).
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentRejection {
    /// The shell refuses the request: it never auto-accepts and has
    /// no entry path for PIN/passkey devices.
    Rejected(String),
}

/// The shell's pairing agent (S5): NoInputNoOutput, and it never
/// accepts anything. "Just Works" SSP pairing needs no agent calls at
/// all; every request-shaped method returning an error aborts that
/// pairing — a PIN/passkey device reports its failure to the panel as
/// not supported from the shell, and NOTHING is ever auto-accepted
/// (BlueZ's confirmation requests included).
struct Agent;

#[zbus::interface(name = "org.bluez.Agent1")]
impl Agent {
    /// BlueZ releases the agent (daemon shutdown or unregister).
    async fn release(&self) {}

    /// BlueZ cancels an in-flight request.
    async fn cancel(&self) {}

    /// Legacy PIN pairing: the shell has no keyboard path for it —
    /// reject (never invent a PIN).
    async fn request_pin_code(&self, _device: ObjectPath<'_>) -> Result<String, AgentRejection> {
        Err(AgentRejection::Rejected(
            "pin code entry is not supported from the shell".into(),
        ))
    }

    /// Legacy passkey entry: rejected for the same reason.
    async fn request_passkey(&self, _device: ObjectPath<'_>) -> Result<u32, AgentRejection> {
        Err(AgentRejection::Rejected(
            "passkey entry is not supported from the shell".into(),
        ))
    }

    /// BlueZ shows a PIN code (display-only, NoInputNoOutput peers);
    /// nothing to display in the panel — succeed as a no-op.
    async fn display_pin_code(&self, _device: ObjectPath<'_>, _pin_code: String) {}

    /// BlueZ shows a passkey; display-only, no-op here.
    async fn display_passkey(&self, _device: ObjectPath<'_>, _passkey: u32, _entered: u16) {}

    /// An INCOMING pairing asks the user to confirm a passkey: the
    /// shell never auto-accepts a pairing request — reject.
    async fn request_confirmation(
        &self,
        _device: ObjectPath<'_>,
        _passkey: u32,
    ) -> Result<(), AgentRejection> {
        Err(AgentRejection::Rejected(
            "incoming pairing confirmations are never auto-accepted".into(),
        ))
    }

    /// An incoming pairing authorization: rejected too.
    async fn request_authorization(&self, _device: ObjectPath<'_>) -> Result<(), AgentRejection> {
        Err(AgentRejection::Rejected(
            "incoming pairing authorizations are never auto-accepted".into(),
        ))
    }

    /// A (paired) device asking to use a service: rejected — outside
    /// this task's scope, and never auto-accepted.
    async fn authorize_service(
        &self,
        _device: ObjectPath<'_>,
        _uuid: String,
    ) -> Result<(), AgentRejection> {
        Err(AgentRejection::Rejected(
            "service authorizations are never auto-accepted".into(),
        ))
    }
}

/// Exports the agent and registers it with `org.bluez.AgentManager1`
/// at `/org/bluez` — the daemon-wide manager; the ADAPTER's interface
/// has no agent methods. `RegisterAgent` registers the shell's agent;
/// `RequestDefaultAgent` routes INCOMING pairings here. Returns
/// whether the registration FULLY landed: the caller records its
/// cached flag only on `true` — a refusal (or a half-answer) is
/// logged and retried on the next command. An `AlreadyExists` reply
/// means the agent IS registered (a retry after a partial success)
/// and counts as success.
fn register_agent(connection: &Connection) -> bool {
    let exported = connection
        .object_server()
        .at(AGENT_PATH, Agent)
        .context("export the pairing agent");
    if let Err(err) = exported {
        eprintln!("oh-shell bluetooth: {err:#}");
        return false;
    }
    let agent_path = ObjectPath::try_from(AGENT_PATH).expect("a valid agent path");
    if let Err(err) = connection.call_method(
        Some(BLUEZ_SERVICE),
        AGENT_MANAGER_PATH,
        Some(AGENT_MANAGER_INTERFACE),
        "RegisterAgent",
        &(&agent_path, AGENT_CAPABILITY),
    ) {
        if !format!("{err}").contains("AlreadyExists") {
            eprintln!("oh-shell bluetooth: RegisterAgent failed: {err:#}");
            return false;
        }
    }
    // Incoming pairing requests route to the DEFAULT agent.
    if let Err(err) = connection.call_method(
        Some(BLUEZ_SERVICE),
        AGENT_MANAGER_PATH,
        Some(AGENT_MANAGER_INTERFACE),
        "RequestDefaultAgent",
        &(&agent_path,),
    ) {
        eprintln!("oh-shell bluetooth: RequestDefaultAgent failed: {err:#}");
        return false;
    }
    true
}

// --- writes (the worker) --------------------------------------------------

/// The write half's worker (the Wi-Fi worker's shape): receives
/// commands until the sender drops, applying each one to the system
/// bus on a lazily-opened connection. Connect/pair attempts report
/// their outcome through `feedback` ([`BtEvent::Attempt`]); every
/// other write converges through BlueZ's own signals. The agent is
/// exported and registered once per connection. Failures are logged
/// and dropped — the UI state always converges through BlueZ's truth.
pub fn serve_commands(commands: std::sync::mpsc::Receiver<BtCommand>, feedback: Sender<BtEvent>) {
    serve_with(
        || connect_system(METHOD_DEADLINE),
        commands,
        feedback,
    );
}

/// The worker's loop with every bus connection built by `connect` —
/// the seam that keeps tests off the machine's real system bus.
fn serve_with(
    connect: impl Fn() -> Result<Connection>,
    commands: std::sync::mpsc::Receiver<BtCommand>,
    feedback: Sender<BtEvent>,
) {
    let mut bus: Option<(Connection, bool)> = None;
    while let Ok(command) = commands.recv() {
        if bus.is_none() {
            match connect() {
                Ok(connection) => bus = Some((connection, false)),
                Err(err) => {
                    eprintln!("oh-shell bluetooth: cannot connect to the system bus: {err:#}");
                    continue;
                }
            }
        }
        let Some((connection, agent_registered)) = bus.as_mut() else {
            unreachable!("the connection is set above on success")
        };
        // The agent rides the worker's connection, registered with
        // the daemon-wide AgentManager1 (no adapter involvement; the
        // registration survives until the connection dies — a dead
        // connection unregisters it implicitly). The cached flag is
        // set ONLY on a full success: a refused registration retries
        // on the next command instead of being recorded as done.
        if !*agent_registered {
            *agent_registered = register_agent(connection);
        }
        // Connect/pair/disconnect run OFF the command loop: a stalled
        // daemon must never block StopDiscovery or any later command.
        // Their verdicts ride `feedback` from the detached call (the
        // connection's method deadline bounds the wait).
        let device = match &command {
            BtCommand::Connect { path, address } => {
                let label = device_label_of(connection, path, address);
                let _ = feedback.send(BtEvent::Attempt(AttemptState {
                    label: label.clone(),
                    address: address.clone(),
                    phase: AttemptPhase::InProgress,
                }));
                Some((path.clone(), "Connect", Some((label, address.clone()))))
            }
            BtCommand::Disconnect { path, address: _ } => {
                Some((path.clone(), "Disconnect", None))
            }
            BtCommand::Pair { path, address } => {
                let label = device_label_of(connection, path, address);
                let _ = feedback.send(BtEvent::Attempt(AttemptState {
                    label: label.clone(),
                    address: address.clone(),
                    phase: AttemptPhase::InProgress,
                }));
                Some((path.clone(), "Pair", Some((label, address.clone()))))
            }
            _ => None,
        };
        if let Some((path, method, attempt)) = device {
            let connection = connection.clone();
            let feedback = feedback.clone();
            std::thread::spawn(move || {
                let phase = match device_call(&connection, &path, method) {
                    Ok(Some(phase)) => Some(phase),
                    Ok(None) => None,
                    Err((text, phase)) => {
                        eprintln!("oh-shell bluetooth: {text}");
                        Some(phase)
                    }
                };
                if let (Some((label, address)), Some(phase)) = (attempt, phase) {
                    let _ = feedback.send(BtEvent::Attempt(AttemptState {
                        label,
                        address,
                        phase,
                    }));
                }
            });
            continue;
        }
        // The remaining arms (power and the scan gate) stay on the
        // loop: BlueZ answers at once, and the connection's method
        // deadline bounds even a wedged daemon. They carry no attempt
        // feedback — the UI converges through BlueZ's own echoes.
        let outcome = match command {
            BtCommand::SetPowered(enabled) => set_powered(connection, enabled)
                .map_err(|err| format!("cannot toggle Bluetooth: {err:#}")),
            BtCommand::StartScan => scan(connection, true)
                .map_err(|err| format!("cannot start the scan: {err:#}")),
            BtCommand::StopScan => scan(connection, false)
                .map_err(|err| format!("cannot stop the scan: {err:#}")),
            _ => unreachable!("the device arms returned above"),
        };
        if let Err(text) = outcome {
            eprintln!("oh-shell bluetooth: {text}");
        }
    }
}

/// The first adapter's object path (sorted), or `None` when BlueZ
/// cannot answer (the honest gate: no command targets an invented
/// adapter).
fn first_adapter_path(connection: &Connection) -> Option<String> {
    let reply = connection
        .call_method(
            Some(BLUEZ_SERVICE),
            BLUEZ_ROOT,
            Some(OBJECT_MANAGER_INTERFACE),
            "GetManagedObjects",
            &(),
        )
        .ok()?;
    let objects: ManagedObjects = reply.body().deserialize().ok()?;
    let mut adapters: Vec<String> = objects
        .iter()
        .filter(|(_, interfaces)| interfaces.contains_key(ADAPTER_INTERFACE))
        .map(|(path, _)| path.to_string())
        .collect();
    adapters.sort();
    adapters.into_iter().next()
}

/// The display label of one device path at command time (falls back
/// to the address; a vanished device still reports honestly).
fn device_label_of(connection: &Connection, path: &str, address: &str) -> String {
    read_bluetooth_state(connection)
        .ok()
        .flatten()
        .and_then(|state| state.devices.iter().find(|device| device.path == path).cloned())
        .map(|device| device.label)
        .unwrap_or_else(|| address.to_string())
}

/// Calls one of the device's no-argument methods (`Connect`,
/// `Disconnect`, `Pair`). The reply (or error) IS the confirmed
/// verdict — BlueZ's synchronous contract; zbus bounds the wait with
/// its own method deadline, so a stalled daemon can never block the
/// worker's later commands forever. `Ok(None)` for the
/// feedback-less methods; a zbus TIMEOUT maps to [`AttemptPhase::TimedOut`]
/// (no verdict, no cleanup — the row's own snapshot closes the story).
fn device_call(connection: &Connection, path: &str, method: &str) -> Result<Option<AttemptPhase>, (String, AttemptPhase)> {
    match connection.call_method(Some(BLUEZ_SERVICE), path, Some(DEVICE_INTERFACE), method, &()) {
        Ok(_) => Ok(Some(AttemptPhase::Succeeded)),
        Err(err) => {
            let text = format!("{method} failed: {err:#}");
            let phase = failure_from_error(&err);
            Err((text, phase))
        }
    }
}

/// Maps one zbus error to the attempt's phase. BlueZ's method errors
/// carry their interface-qualified name: authentication shapes read
/// as "needs an entry the shell cannot do"; anything else is the
/// honest generic failure. A plain timeout is NO verdict
/// ([`AttemptPhase::TimedOut`]): never a failure, never a cleanup
/// trigger (and the shell never removes pairings at all).
fn failure_from_error(err: &zbus::Error) -> AttemptPhase {
    // zbus surfaces a deadline as the `Timeout` variant or as an
    // error whose text names the timeout; both are unconfirmed —
    // reported as TimedOut, never Failed.
    let timed_out = format!("{err}").to_lowercase().contains("timed out");
    if timed_out {
        return AttemptPhase::TimedOut;
    }
    let name = match err {
        zbus::Error::MethodError(_interface, name, _message) => name.as_deref(),
        _ => None,
    };
    AttemptPhase::Failed(failure_from_error_name(name))
}

/// Toggles the adapter's master power through the standard Properties
/// interface; BlueZ's echo repaints the pill (never optimistic UI).
fn set_powered(connection: &Connection, enabled: bool) -> Result<()> {
    let Some(adapter_path) = first_adapter_path(connection) else {
        anyhow::bail!("no Bluetooth adapter to toggle");
    };
    connection
        .call_method(
            Some(BLUEZ_SERVICE),
            adapter_path.as_str(),
            Some(PROPERTIES_INTERFACE),
            "Set",
            &(ADAPTER_INTERFACE, "Powered", Value::from(enabled)),
        )
        .context("set Adapter1.Powered")?;
    Ok(())
}

/// Starts or stops the adapter's discovery (the panel-open scan rule:
/// StartDiscovery only while the panel is open, StopDiscovery on
/// close). An already-in-progress StartDiscovery is an honest no-op
/// (BlueZ refuses with `InProgress`; logged, not fatal).
fn scan(connection: &Connection, start: bool) -> Result<()> {
    let Some(adapter_path) = first_adapter_path(connection) else {
        anyhow::bail!("no Bluetooth adapter to scan with");
    };
    let method = if start { "StartDiscovery" } else { "StopDiscovery" };
    match connection.call_method(
        Some(BLUEZ_SERVICE),
        adapter_path.as_str(),
        Some(ADAPTER_INTERFACE),
        method,
        &(),
    ) {
        Ok(_) => Ok(()),
        Err(err) => {
            let text = format!("{err}");
            if text.contains("InProgress") {
                Ok(()) // already scanning (or already stopped): the echo converges
            } else {
                Err(err).context(method)
            }
        }
    }
}

// (tests appended alongside the implementations)
#[cfg(test)]
mod tests;
