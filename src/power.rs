//! F18 T1 (S2, S3): battery (UPower) and power-profile
//! (power-profiles-daemon) state for the rail's status pill and the
//! power panel.
//!
//! Design contract, mirroring the tray watcher (`tray.rs`):
//!
//! - **[`watch`] is a blocking loop on the SYSTEM bus**, meant to run in
//!   its own `std::thread`: every state change arrives as a typed
//!   [`PowerEvent`] through the calloop channel — signal-driven, never
//!   polled, no subprocess per refresh, idle CPU stays ~0.
//! - **Two connections per session**: the narrow-rule signal iterators
//!   live on their own connection and every property read happens on a
//!   second one, so a bounded signal queue can never stall the socket
//!   reader a blocking read is waiting on.
//! - **Narrow subscriptions** (one rule per watched subject, with arg0
//!   interface filters): unrelated traffic is filtered by the bus
//!   itself and never reaches a queue.
//! - **Lost sessions invalidate**: a bus error or an exhausted signal
//!   stream sends `None` for both sources — the icons vanish instead of
//!   freezing stale — and reconnects with the bounded backoff.
//! - **Battery** state is UPower's aggregate DisplayDevice
//!   (`org.freedesktop.UPower` → `/org/freedesktop/UPower/devices/DisplayDevice`,
//!   interface `org.freedesktop.UPower.Device`): present + percentage +
//!   charge state, followed through `PropertiesChanged` (upowerd marks
//!   every property `emits-change`). No battery, or no UPower, emits
//!   `None` — the rail draws no icon (S2's gate).
//! - **Power profiles** prefer the newer `org.freedesktop.UPower.PowerProfiles`
//!   and fall back to the classic `net.hadess.PowerProfiles` (both verified
//!   on the reference machine; the daemon exposes the same shapes under
//!   either name). Service absent → `None` → no icon (S3's gate).
//! - **External changes ride the same signals**: both services declare
//!   `ActiveProfile`/battery properties `emits-change`, so a change made
//!   outside the shell (or by the daemon itself) re-snapshots state. The
//!   shell never paints optimistic state. `NameOwnerChanged` covers
//!   daemon restarts, including a hand-off between the two profile
//!   service names; a bus error reconnects with bounded exponential
//!   backoff (the tray's rule).
//! - **Installed-but-inactive daemons are activated once per session**
//!   (L13): before the first snapshot the watcher asks the bus
//!   (`org.freedesktop.DBus.StartServiceByName`) to start upower and
//!   power-profiles-daemon, with an explicit method deadline and always
//!   off the UI thread (it runs on the watcher thread). Every failure
//!   (not installed, masked, wedged, already running) stays a silent
//!   absence — `None` → no icon — and there is no retry loop.
//! - **Writes are separate**: [`serve_commands`] is a worker thread
//!   owning the [`PowerCommand`] receiver. It connects to the system bus
//!   lazily on the first switch and sets `ActiveProfile` through
//!   `org.freedesktop.DBus.Properties` — the daemon's own echo repaints
//!   the UI through the watcher above. All D-Bus work happens off the
//!   UI thread.
//!
//! Tests drive [`observe_connection`] and [`set_active_profile`] against
//! a PRIVATE bus with fake UPower / power-profiles-daemon peers, so a
//! test run never touches this machine's real power state.

use anyhow::{Context, Result};
use calloop::channel::Sender;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel as forward_channel, Sender as ForwardSender};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, MessageIterator};
use zbus::blocking::fdo::DBusProxy;
use zbus::message::Type;
use zbus::names::{BusName, WellKnownName};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

/// UPower's well-known name (system bus).
pub const UPOWER_SERVICE: &str = "org.freedesktop.UPower";
/// UPower's root object.
pub const UPOWER_PATH: &str = "/org/freedesktop/UPower";
/// UPower's root interface (`GetDisplayDevice`, `DeviceAdded`, ...).
pub const UPOWER_INTERFACE: &str = "org.freedesktop.UPower";
/// One UPower device's interface (the DisplayDevice's included).
pub const DEVICE_INTERFACE: &str = "org.freedesktop.UPower.Device";
/// The standard properties interface both services signal through.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// `org.freedesktop.DBus` (NameOwnerChanged).
pub const DBUS_INTERFACE: &str = "org.freedesktop.DBus";
/// The newer profile service name (power-profiles-daemon ≥ 0.14, the
/// reference machine's 0.30 exposes it alongside the old one).
pub const PROFILES_SERVICE_NEW: &str = "org.freedesktop.UPower.PowerProfiles";
/// The newer profile object path.
pub const PROFILES_PATH_NEW: &str = "/org/freedesktop/UPower/PowerProfiles";
/// The classic profile service name (net.hadess.PowerProfiles, kept for
/// older daemons).
pub const PROFILES_SERVICE_OLD: &str = "net.hadess.PowerProfiles";
/// The classic profile object path.
pub const PROFILES_PATH_OLD: &str = "/net/hadess/PowerProfiles";
/// UPower `Device.Type` for a battery.
pub const DEVICE_TYPE_BATTERY: u32 = 2;

/// How the aggregate battery is charging (UPower `Device.State`, u).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChargeState {
    /// UPower State 1 (Charging) or 5 (pending charge).
    Charging,
    /// UPower State 2 (Discharging), 6 (pending discharge) or 3 (empty).
    Discharging,
    /// UPower State 4 (fully charged).
    Full,
    /// UPower State 0 (unknown) — reported as-is, never guessed.
    Unknown,
}

/// The aggregate battery's live snapshot (S2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BatteryState {
    /// UPower `Percentage`, 0.0..=100.0 as reported (rounded only on
    /// display).
    pub percentage: f64,
    /// UPower `State` mapped to the four states the shell shows.
    pub charging: ChargeState,
}

/// power-profiles-daemon's state (S3).
#[derive(Clone, Debug, PartialEq)]
pub struct ProfilesState {
    /// The profile names the daemon offers, in daemon order
    /// (`Profiles` property, each dict's `Profile` entry).
    pub available: Vec<String>,
    /// The active profile's name (`ActiveProfile`).
    pub active: String,
}

/// One power-state update for the shell state (the tray's typed-event
/// rule). `None` always means "nothing to show", never "unknown".
#[derive(Clone, Debug, PartialEq)]
pub enum PowerEvent {
    /// The aggregate battery snapshot (S2); `None` = no battery → the
    /// rail draws no icon.
    Battery(Option<BatteryState>),
    /// The profile service snapshot (S3); `None` = no service → the
    /// rail draws no icon.
    Profiles(Option<ProfilesState>),
}

/// One user-initiated power action (the audio backend's command rule).
#[derive(Clone, Debug, PartialEq)]
pub enum PowerCommand {
    /// Switch the active profile; the daemon rejects unknown names and
    /// the shell gates against the daemon's own list first.
    SetProfile(String),
}

/// UPower `Device.State` (u) → the charge state the shell shows.
pub fn charge_state(raw: u32) -> ChargeState {
    match raw {
        1 | 5 => ChargeState::Charging,    // charging, pending-charge
        2 | 3 | 6 => ChargeState::Discharging, // discharging, empty, pending-discharge
        4 => ChargeState::Full,
        _ => ChargeState::Unknown, // 0 (unknown) and anything out of range
    }
}

/// The DisplayDevice → battery gate + snapshot (S2: no battery → no
/// icon). Only a present battery counts; every other shape (absent,
/// LinePower, UPS-as-display) is `None`.
pub fn display_battery(
    present: bool,
    kind: u32,
    percentage: f64,
    raw_state: u32,
) -> Option<BatteryState> {
    if !present || kind != DEVICE_TYPE_BATTERY {
        return None;
    }
    Some(BatteryState { percentage, charging: charge_state(raw_state) })
}

/// Which profile service this machine runs, newer name first (S3).
/// Returns `(service name, object path)`; `None` when neither name has
/// an owner (service absent → no icon).
pub fn profile_service(
    has_owner: impl Fn(&str) -> bool,
) -> Option<(&'static str, &'static str)> {
    if has_owner(PROFILES_SERVICE_NEW) {
        Some((PROFILES_SERVICE_NEW, PROFILES_PATH_NEW))
    } else if has_owner(PROFILES_SERVICE_OLD) {
        Some((PROFILES_SERVICE_OLD, PROFILES_PATH_OLD))
    } else {
        None
    }
}

/// The watched services that are D-Bus-activatable (L13): upower and
/// power-profiles-daemon ship standard activation entries
/// (`/usr/share/dbus-1/system-services/*.service`), so a daemon can be
/// installed yet INACTIVE — and a session that only ever asked
/// `NameHasOwner` never started it, so the battery/profile icons never
/// appeared on such a laptop. One activation request per session brings
/// them up. NetworkManager is deliberately absent: its watcher leaves
/// NM alone by design.
const ACTIVATABLE_SERVICES: &[&str] =
    &[UPOWER_SERVICE, PROFILES_SERVICE_NEW, PROFILES_SERVICE_OLD];

/// The activation calls' deadline. A wedged or masked activator delays
/// the session once, by at most this much, and never blocks the
/// snapshot reads (they run on their own connection with their own
/// rules). A daemon that comes up after the deadline still lands
/// through `NameOwnerChanged` — no retry loop is needed for that.
const ACTIVATION_DEADLINE: Duration = Duration::from_secs(5);

/// The battery line the panel (and a future tip) shows (S2: percentage
/// and state). Rounding is display-only: half-up to a whole percent.
pub fn battery_line(battery: &BatteryState) -> String {
    let percent = battery.percentage.round() as i64;
    let state = match battery.charging {
        ChargeState::Charging => " · charging",
        ChargeState::Discharging => " · discharging",
        ChargeState::Full => " · full",
        ChargeState::Unknown => "",
    };
    format!("Battery · {}%{}", percent, state)
}

/// Parses the profile service's `GetAll` answers (`Profiles` aa{sv} and
/// `ActiveProfile` s) into a [`ProfilesState`]. `None` on a missing
/// property — a half-answered daemon shows nothing rather than an
/// invented list.
/// One variant level off a property value (a{sv}'s `v` wrapper);
/// anything else comes back unchanged.
fn unwrap_variant<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
    match value {
        Value::Value(inner) => inner.as_ref(),
        other => other,
    }
}

pub fn parse_profiles_state(
    profiles: Option<&Value<'_>>,
    active: Option<&Value<'_>>,
) -> Option<ProfilesState> {
    // a{sv} values arrive variant-wrapped (the D-Bus property shape);
    // one unwrap level exposes the concrete value.
    let Value::Array(list) = profiles.map(unwrap_variant)? else {
        return None;
    };
    let active = active.map(unwrap_variant)?;
    let active = active.downcast_ref::<String>().ok()?;
    let mut available = Vec::new();
    for entry in list.iter() {
        let Value::Dict(dict) = unwrap_variant(entry) else {
            return None;
        };
        let mut name = None;
        for (key, value) in dict.iter() {
            if key.downcast_ref::<String>().as_deref() == Ok("Profile") {
                name = value.downcast_ref::<String>().ok();
            }
        }
        match name {
            Some(name) => available.push(name),
            None => return None,
        }
    }
    Some(ProfilesState { available, active })
}

/// Signal classification, pure so it is unit tested without a bus
/// (the tray's rule). `arg0` is a `PropertiesChanged` signal's first
/// argument (the interface that changed); `path` is the signal's
/// object path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalKind {
    /// The DisplayDevice's properties changed.
    BatteryChange,
    /// The profile service's properties changed (either name).
    ProfilesChange,
    /// UPower gained or lost a device (the DisplayDevice may have
    /// appeared).
    UpowerMembership,
    /// A well-known name changed owner (a daemon restarted).
    NameOwnerChanged,
    /// Anything else the shell ignores.
    Other,
}

/// Classifies one signal for the power watcher.
pub fn classify_signal(
    interface: Option<&str>,
    member: Option<&str>,
    path: Option<&str>,
    display_path: &str,
    arg0: Option<&str>,
) -> SignalKind {
    match (interface, member) {
        (Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")) => match arg0 {
            Some(DEVICE_INTERFACE) if path == Some(display_path) => SignalKind::BatteryChange,
            Some(PROFILES_SERVICE_NEW) | Some(PROFILES_SERVICE_OLD) => SignalKind::ProfilesChange,
            _ => SignalKind::Other,
        },
        (Some(UPOWER_INTERFACE), Some("DeviceAdded" | "DeviceRemoved")) => {
            SignalKind::UpowerMembership
        }
        (Some(DBUS_INTERFACE), Some("NameOwnerChanged")) => SignalKind::NameOwnerChanged,
        _ => SignalKind::Other,
    }
}

/// The watcher entry point (the tray's shape): blocking loop with
/// bounded exponential backoff, meant for its own thread. Returns when
/// the event receiver is dropped (the send failing), never on its own.
/// `true` when a name currently has an owner on the bus; anything
/// ambiguous reads as absent (honest gates, never optimistic ones).
fn has_owner(dbus: &DBusProxy<'_>, name: &str) -> bool {
    let Ok(bus_name) = BusName::try_from(name) else {
        return false;
    };
    dbus.name_has_owner(bus_name).unwrap_or(false)
}

/// The watcher entry point (the tray's shape): blocking loop with
/// bounded exponential backoff, meant for its own thread. Returns when
/// the event receiver is dropped (the send failing), never on its own.
/// How one connected session ended (see [`observe_connection`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The event receiver is gone: the shell is shutting down.
    Closed,
    /// The signal stream ended (bus closed or an iterator errored):
    /// reconnect-worthy.
    StreamEnded,
}

/// The rules the watcher subscribes with — deliberately narrow. One
/// rule per watched subject, each pinning its interface (and the
/// changed-property interface via `arg0`), so the bus itself filters
/// everything else and unrelated traffic never reaches a queue.
pub(crate) fn signal_rules() -> Result<Vec<MatchRule<'static>>> {
    Ok(vec![
        // The DisplayDevice's property changes (battery gate + numbers).
        MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(PROPERTIES_INTERFACE)?
            .member("PropertiesChanged")?
            .arg(0, DEVICE_INTERFACE)?
            .build(),
        // Each profile service's property changes, pinned to its own
        // object path (newer name first).
        MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(PROPERTIES_INTERFACE)?
            .member("PropertiesChanged")?
            .path(PROFILES_PATH_NEW)?
            .arg(0, PROFILES_SERVICE_NEW)?
            .build(),
        MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(PROPERTIES_INTERFACE)?
            .member("PropertiesChanged")?
            .path(PROFILES_PATH_OLD)?
            .arg(0, PROFILES_SERVICE_OLD)?
            .build(),
        // UPower's own interface: DeviceAdded/DeviceRemoved (the
        // DisplayDevice may appear on a machine that gains a battery).
        MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(UPOWER_INTERFACE)?
            .build(),
        // Daemon restarts, including a hand-off between the two profile
        // service names.
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(DBUS_INTERFACE)?
            .member("NameOwnerChanged")?
            .build(),
    ])
}

/// The watcher entry point (the tray's shape): blocking loop with
/// bounded exponential backoff, meant for its own thread. A lost
/// session (bus error or exhausted signal stream) sends `None` for both
/// sources — the icons vanish instead of freezing stale — and
/// reconnects. Returns when the event receiver is dropped, never on its
/// own.
pub fn watch(events: Sender<PowerEvent>) -> Result<()> {
    watch_connecting(|| Connection::system().map_err(Into::into), events)
}

/// [`watch`] over a caller-supplied connect function — the seam the
/// tests drive against private buses.
fn watch_connecting<F>(connect: F, events: Sender<PowerEvent>) -> Result<()>
where
    F: Fn() -> Result<Connection>,
{
    let mut backoff = Backoff::default();
    let mut last_error: Option<String> = None;
    loop {
        let started = Instant::now();
        match watch_once(&connect, &events) {
            Ok(End::Closed) => return Ok(()),
            outcome => {
                // One line per distinct failure: a bus that keeps
                // refusing must not turn into a log flood while the
                // backoff grows (the tray's rule).
                let text = match &outcome {
                    Ok(End::StreamEnded) => {
                        "the system-bus signal stream ended; reconnecting".to_string()
                    }
                    Err(err) => format!("{err:#}"),
                    Ok(End::Closed) => unreachable!("handled above"),
                };
                if last_error.as_deref() != Some(text.as_str()) {
                    eprintln!("oh-shell power: {text}");
                    last_error = Some(text);
                }
                // The sources are unreachable: invalidate the shown
                // state instead of leaving stale icons.
                let _ = events.send(PowerEvent::Battery(None));
                let _ = events.send(PowerEvent::Profiles(None));
            }
        }
        // A session that survived a while resets the backoff; only
        // repeated immediate failures grow it.
        if started.elapsed() >= Duration::from_secs(5) {
            backoff.reset();
        }
        std::thread::sleep(backoff.next_delay());
    }
}

fn watch_once<F>(connect: &F, events: &Sender<PowerEvent>) -> Result<End>
where
    F: Fn() -> Result<Connection>,
{
    // Two connections per session: the signal iterators' bounded
    // queues live on their own connection, so a full queue can never
    // stall the socket reader a blocking property read is waiting on.
    let signals = connect().context("connect to the system bus")?;
    let reads = connect().context("connect to the system bus (reads)")?;
    let stop = AtomicBool::new(false);
    observe_connection(&signals, &reads, events, &stop)
}

/// Run one connected session: snapshot both sources (on `reads`), then
/// follow narrow-rule signals until the bus closes, the stream ends, or
/// the receiver drops.
///
/// Split from [`watch_once`] so tests can drive it against a private bus.
pub fn observe_connection(
    signals: &Connection,
    reads: &Connection,
    events: &Sender<PowerEvent>,
    stop: &AtomicBool,
) -> Result<End> {
    observe_connection_with_activation(signals, reads, events, stop, connect_activation)
}

/// The system bus with the activation deadline baked in: a dedicated,
/// short-lived connection that the activation phase uses and drops, so
/// a slow-to-answer bus can never inherit the session's own rules.
fn connect_activation() -> Result<Connection> {
    zbus::blocking::connection::Builder::system()?
        .method_timeout(ACTIVATION_DEADLINE)
        .build()
        .map_err(Into::into)
}

/// [`observe_connection`] with the activation phase caller-supplied —
/// the seam the tests drive against private buses.
pub(crate) fn observe_connection_with_activation<F>(
    signals: &Connection,
    reads: &Connection,
    events: &Sender<PowerEvent>,
    stop: &AtomicBool,
    activate: F,
) -> Result<End>
where
    F: Fn() -> Result<Connection>,
{
    // L13: installed-but-inactive daemons never appeared — the session
    // answered `has_owner` without ever asking the bus to start the
    // daemon. Ask once, before the first snapshot; every failure stays
    // an honest absence (`activate_services` is silent by design).
    activate_services(activate);
    // Subscribe first, snapshot second: nothing can be missed between
    // the initial read and the signal stream (the tray's rule). One
    // iterator per narrow rule; each forwards into one shared queue so
    // no rule can starve another (a blocking `next()` per iterator
    // would).
    let rules = signal_rules().context("build the signal match rules")?;
    let (forward_tx, forward_rx) = forward_channel::<zbus::Message>();
    for rule in rules {
        let mut iterator = MessageIterator::for_match_rule(rule, signals, Some(64))
            .context("subscribe to system-bus signals")?;
        let tx: ForwardSender<zbus::Message> = forward_tx.clone();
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

    // Initial snapshots: absent services are states (None), not
    // failures — a desktop without a battery or without
    // power-profiles-daemon draws no icons (S2/S3 gates).
    alive &= send_battery_snapshot(reads, &dbus, events)?;
    alive &= send_profiles_snapshot(reads, &dbus, events)?;

    // The DisplayDevice's object path (re-resolved on membership and
    // ownership events); the narrow rules already keep other devices'
    // property changes out.
    let mut display_path = read_display_path(reads).unwrap_or_default();

    let end = loop {
        if stop.load(Ordering::Relaxed) {
            break End::Closed;
        }
        let message = match forward_rx.recv() {
            Ok(message) => message,
            // Every forwarding thread is gone: the stream ended.
            Err(_) => break End::StreamEnded,
        };
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());
        let path = header.path().map(|path| path.as_str());
        // PropertiesChanged's first argument: the interface that
        // changed. The signal body is the struct (sa{sv}as) —
        // deserialized as its tuple shape, never as a bare string.
        let arg0: Option<String> = if member == Some("PropertiesChanged") {
            message
                .body()
                .deserialize::<(String, std::collections::HashMap<String, OwnedValue>, Vec<String>)>()
                .ok()
                .map(|(interface, _changed, _invalidated)| interface)
        } else {
            None
        };
        match classify_signal(interface, member, path, &display_path, arg0.as_deref()) {
            SignalKind::BatteryChange => {
                alive &= send_battery_snapshot(reads, &dbus, events)?;
            }
            SignalKind::ProfilesChange => {
                alive &= send_profiles_snapshot(reads, &dbus, events)?;
            }
            SignalKind::UpowerMembership => {
                // The DisplayDevice may have appeared (or changed);
                // re-resolve the path the battery signals must match.
                display_path = read_display_path(reads).unwrap_or_default();
                alive &= send_battery_snapshot(reads, &dbus, events)?;
            }
            SignalKind::NameOwnerChanged => {
                let Some((name, _old, _new)) =
                    message.body().deserialize::<(String, String, String)>().ok()
                else {
                    continue;
                };
                if name == UPOWER_SERVICE {
                    display_path = read_display_path(reads).unwrap_or_default();
                    alive &= send_battery_snapshot(reads, &dbus, events)?;
                } else if name == PROFILES_SERVICE_NEW || name == PROFILES_SERVICE_OLD {
                    // A daemon restarted, or handed off between the two
                    // service names: re-pick and re-snapshot.
                    alive &= send_profiles_snapshot(reads, &dbus, events)?;
                }
            }
            SignalKind::Other => {}
        }
        if !alive {
            break End::Closed;
        }
    };
    // The forwarding threads end on their own once this receiver (and
    // the connection they hold) is gone.
    Ok(end)
}

/// `true` when the receiver still lives (the tray's send rule).
fn send(events: &Sender<PowerEvent>, event: PowerEvent) -> Result<bool> {
    Ok(events.send(event).is_ok())
}

/// Snapshots the battery from the DisplayDevice and sends it. UPower
/// absent -> `Battery(None)`; a read failure on a present daemon is
/// logged once and also reports `None` (honest absence, never invented
/// state).
fn send_battery_snapshot(
    connection: &Connection,
    dbus: &DBusProxy<'_>,
    events: &Sender<PowerEvent>,
) -> Result<bool> {
    let battery = if !has_owner(dbus, UPOWER_SERVICE) {
        None
    } else {
        match read_battery(connection) {
            Ok(battery) => battery,
            Err(err) => {
                eprintln!("oh-shell power: cannot read the battery state: {err:#}");
                None
            }
        }
    };
    send(events, PowerEvent::Battery(battery))
}

/// Snapshots the profile service (newer name first) and sends it.
/// Neither name owned -> `Profiles(None)`; a read failure on an owned
/// daemon is logged once and also reports `None`.
fn send_profiles_snapshot(
    connection: &Connection,
    dbus: &DBusProxy<'_>,
    events: &Sender<PowerEvent>,
) -> Result<bool> {
    let profiles = match profile_service(|name| has_owner(dbus, name)) {
        None => None,
        Some((service, path)) => match read_profiles(connection, service, path) {
            Ok(profiles) => profiles,
            Err(err) => {
                eprintln!("oh-shell power: cannot read the power profiles: {err:#}");
                None
            }
        },
    };
    send(events, PowerEvent::Profiles(profiles))
}

/// Reads the DisplayDevice's object path (`GetDisplayDevice`).
fn read_display_path(connection: &Connection) -> Result<String> {
    let reply = connection.call_method(
        Some(UPOWER_SERVICE),
        UPOWER_PATH,
        Some(UPOWER_INTERFACE),
        "GetDisplayDevice",
        &(),
    )?;
    let path: OwnedObjectPath = reply.body().deserialize()?;
    Ok(path.to_string())
}

/// The DisplayDevice -> battery snapshot (S2). Every `None` here is a
/// real gate result: absent daemon handled by the caller, absent
/// battery / non-battery type here.
fn read_battery(connection: &Connection) -> Result<Option<BatteryState>> {
    let path = read_display_path(connection)?;
    let props = get_all_properties(connection, UPOWER_SERVICE, &path, DEVICE_INTERFACE)?;
    // a{sv} values arrive variant-wrapped; downcast_ref unwraps one
    // level (the crate's dynamic-type rule).
    let prop = |name: &str| props.get(name).map(|value| value.deref());
    let present = prop("IsPresent").and_then(|value| value.downcast_ref::<bool>().ok());
    let kind = prop("Type").and_then(|value| value.downcast_ref::<u32>().ok());
    let percentage = prop("Percentage").and_then(|value| value.downcast_ref::<f64>().ok());
    let state = prop("State").and_then(|value| value.downcast_ref::<u32>().ok());
    match (present, kind, percentage, state) {
        (Some(present), Some(kind), Some(percentage), Some(state)) => {
            Ok(display_battery(present, kind, percentage, state))
        }
        _ => Ok(None),
    }
}

/// The profile service's snapshot (S3): `Profiles` + `ActiveProfile`.
fn read_profiles(
    connection: &Connection,
    service: &str,
    path: &str,
) -> Result<Option<ProfilesState>> {
    let props = get_all_properties(connection, service, path, service)?;
    Ok(parse_profiles_state(
        props.get("Profiles").map(|value| value.deref()),
        props.get("ActiveProfile").map(|value| value.deref()),
    ))
}

/// One service's `GetAll` - the only read shape the watcher uses (one
/// call per source per event; no polling).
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

/// Asks the bus (`org.freedesktop.DBus.StartServiceByName`) to start
/// each watched service, ONCE per watcher session, before the first
/// snapshot — on the watcher thread, never the UI thread. Every
/// failure is silent by design: not installed (`ServiceUnknown`),
/// masked or wedged past the deadline, already running — all stay a
/// plain absence (`None` → no icon). No retry loop: the next session
/// (the bounded-backoff reconnect) asks again, once.
fn activate_services<F>(connect: F)
where
    F: Fn() -> Result<Connection>,
{
    let Ok(connection) = connect() else {
        return; // no bus at all: the session's snapshots answer absence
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
        Self {
            current: min,
            min,
            max,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.current;
        self.current = delay.saturating_mul(2).min(self.max);
        delay
    }

    /// Start over after a session that survived a while (the tray's
    /// rule: only repeated immediate failures grow the delay).
    fn reset(&mut self) {
        self.current = self.min;
    }
}

/// The write half's worker (the audio command pattern): receives
/// commands until the sender drops and applies each one to the system
/// bus, connecting lazily on the first command. Failures are logged and
/// dropped - the UI state always converges through the daemon's own
/// signals, never through an optimistic write.
pub fn serve_commands(commands: std::sync::mpsc::Receiver<PowerCommand>) {
    let mut bus: Option<Connection> = None;
    while let Ok(command) = commands.recv() {
        let PowerCommand::SetProfile(name) = command;
        if bus.is_none() {
            match Connection::system() {
                Ok(connection) => bus = Some(connection),
                Err(err) => {
                    eprintln!("oh-shell power: cannot connect to the system bus: {err:#}");
                    continue;
                }
            }
        }
        let Some(connection) = bus.as_ref() else {
            unreachable!("the connection is set above on success")
        };
        if let Err(err) = set_active_profile(connection, &name) {
            eprintln!("oh-shell power: cannot switch to {name:?}: {err:#}");
            // A stale connection (the bus or the daemon restarted)
            // reconnects on the next command.
            bus = None;
        }
    }
}

/// Sets the active profile on an already-connected bus, newer service
/// name first. Split from [`serve_commands`] so tests can drive it
/// against a private bus. Returns the service the write went to.
pub fn set_active_profile(
    connection: &Connection,
    name: &str,
) -> Result<(&'static str, &'static str)> {
    let dbus = DBusProxy::new(connection).context("create org.freedesktop.DBus proxy")?;
    let (service, path) = profile_service(|name| has_owner(&dbus, name))
        .context("no power-profiles-daemon is running")?;
    connection
        .call_method(
            Some(service),
            path,
            Some(PROPERTIES_INTERFACE),
            "Set",
            &(service, "ActiveProfile", Value::from(name)),
        )
        .with_context(|| format!("the daemon refused {name:?}"))?;
    Ok((service, path))
}

// (tests appended in the GREEN step alongside the implementations)
#[cfg(test)]
mod tests;
