//! F18 T2 Wi-Fi tests. Everything runs against a PRIVATE dbus-daemon
//! started per test (the power suite's rule): a fake NetworkManager
//! stands in for the real system service, so a test run never reads or
//! changes this machine's real network or radio state. Read-only
//! introspection of the real system bus happens nowhere: the watcher
//! and worker entry points that open `Connection::system()` are tested
//! through their split connection-taking halves.

use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::connection::Builder as BlockingBuilder;
use zbus::zvariant::{ObjectPath, Value};

// ---- pure mapping --------------------------------------------------------

#[test]
fn ap_flags_map_to_the_four_security_classes() {
    assert_eq!(security_from_flags(0, 0, 0), Security::Open);
    assert_eq!(security_from_flags(AP_SEC_PSK, 0, 0), Security::Open, "flags is not the caps word");
    assert_eq!(security_from_flags(AP_FLAG_PRIVACY, 0, 0), Security::Unsupported, "WEP");
    assert_eq!(security_from_flags(0, AP_SEC_PSK, 0), Security::Psk, "WPA2 personal");
    assert_eq!(security_from_flags(0, 0, AP_SEC_PSK), Security::Psk, "RSN personal");
    assert_eq!(security_from_flags(0, 0, AP_SEC_SAE), Security::Sae, "WPA3");
    assert_eq!(
        security_from_flags(0, AP_SEC_PSK, AP_SEC_SAE),
        Security::Sae,
        "mixed WPA2/WPA3 is SAE-capable"
    );
    assert_eq!(security_from_flags(0, AP_SEC_PSK, AP_SEC_SAE | AP_SEC_802_1X), Security::Unsupported, "enterprise wins over every personal shape");
    assert_eq!(security_from_flags(0, AP_SEC_802_1X, 0), Security::Unsupported, "802.1X");
}

#[test]
fn only_enterprise_is_not_connectable_and_personal_needs_a_password() {
    assert!(connectable(Security::Open));
    assert!(connectable(Security::Psk));
    assert!(connectable(Security::Sae));
    assert!(!connectable(Security::Unsupported), "S4: 802.1X is shown as not connectable");
    let opens_entry = |security| matches!(security, Security::Psk | Security::Sae);
    assert!(!opens_entry(Security::Open), "open rows connect without a prompt");
    assert!(opens_entry(Security::Psk) && opens_entry(Security::Sae), "personal secured rows open the entry");
    assert!(!opens_entry(Security::Unsupported), "unsupported rows never open the entry");
}

#[test]
fn ssid_strings_are_lossy_and_drop_trailing_nul_padding() {
    assert_eq!(ssid_string(b"casa"), "casa");
    assert_eq!(ssid_string(b"casa\0\0"), "casa", "NM pads SSIDs with NULs");
    assert_eq!(ssid_string(b""), "");
    assert_eq!(ssid_string(b"\0"), "");
    assert_eq!(ssid_string(b"caf\xe9"), "caf\u{FFFD}", "raw bytes render lossily, never guessed");
}

#[test]
fn strength_quarters_into_bar_counts() {
    assert_eq!(signal_bars(0), 1, "an AP that answered has at least one bar");
    assert_eq!(signal_bars(24), 1);
    assert_eq!(signal_bars(25), 2);
    assert_eq!(signal_bars(50), 3);
    assert_eq!(signal_bars(74), 3);
    assert_eq!(signal_bars(75), 4);
    assert_eq!(signal_bars(100), 4);
}

fn ap(ssid: &[u8], strength: u8, flags: u32, wpa: u32, rsn: u32, path: &str) -> RawAp {
    RawAp {
        ssid: ssid.to_vec(),
        strength,
        flags,
        wpa,
        rsn,
        path: path.to_string(),
        device: "/org/freedesktop/NetworkManager/Devices/3".to_string(),
    }
}

#[test]
fn networks_dedup_by_ssid_bytes_keeping_the_strongest_ap() {
    let aps = [
        ap(b"casa", 40, 0, AP_SEC_PSK, 0, AP_CASA_WEAK),
        ap(b"free", 30, 0, 0, 0, AP_FREE),
        ap(b"casa", 80, 0, AP_SEC_PSK, 0, AP_CASA_STRONG),
        ap(b"uni", 60, AP_FLAG_PRIVACY, AP_SEC_802_1X, 0, AP_UNI),
    ];
    let saved = [SavedNetwork {
        ssid: b"casa".to_vec(),
        path: "/saved/casa".to_string(),
    }];
    let active = [b"free".to_vec()];
    let networks = dedup_networks(&aps, &saved, &active);
    // Strongest first; the mesh's two `casa` APs collapsed into one
    // entry carrying the strongest AP's identity.
    assert_eq!(networks.len(), 3, "one entry per SSID, not per AP");
    assert_eq!(networks[0].ssid, "casa");
    assert_eq!(networks[0].strength, 80);
    assert_eq!(networks[0].ap, AP_CASA_STRONG, "the activate target is the strongest AP");
    assert!(networks[0].saved);
    assert_eq!(networks[0].saved_path.as_deref(), Some("/saved/casa"));
    assert!(!networks[0].connected);
    assert_eq!(networks[1].ssid, "uni");
    assert_eq!(networks[1].security, Security::Unsupported);
    assert!(!networks[1].saved);
    assert!(!connectable(networks[1].security), "S4: shown but not connectable");
    assert_eq!(networks[2].ssid, "free");
    assert!(networks[2].connected, "the activated SSID is marked");
    assert_eq!(networks[2].security, Security::Open);
    assert_eq!(networks[2].saved_path, None);
}

#[test]
fn equal_strength_ties_break_by_ssid_bytes_deterministically() {
    let aps = [ap(b"b", 50, 0, 0, 0, AP_UNI), ap(b"a", 50, 0, 0, 0, AP_FREE)];
    let networks = dedup_networks(&aps, &[], &[]);
    assert_eq!(
        networks.iter().map(|entry| entry.ssid.as_str()).collect::<Vec<_>>(),
        ["a", "b"],
        "ties sort by raw bytes, never bus order"
    );
}

#[test]
fn only_the_secrets_reason_reads_as_refused_secrets() {
    assert_eq!(failure_from_reason(REASON_NO_SECRETS), AttemptFailure::SecretsRejected);
    assert_eq!(failure_from_reason(0), AttemptFailure::Other);
    assert_eq!(failure_from_reason(2), AttemptFailure::Other);
    assert_eq!(failure_from_reason(39), AttemptFailure::Other);
}

#[test]
fn signals_classify_by_interface_and_member() {
    assert_eq!(
        classify_signal(Some(NM_INTERFACE), Some("DeviceAdded")),
        SignalKind::RootMembership
    );
    assert_eq!(
        classify_signal(Some(NM_INTERFACE), Some("DeviceRemoved")),
        SignalKind::RootMembership
    );
    assert_eq!(
        classify_signal(Some(WIRELESS_INTERFACE), Some("AccessPointAdded")),
        SignalKind::ApMembership
    );
    assert_eq!(
        classify_signal(Some(WIRELESS_INTERFACE), Some("AccessPointRemoved")),
        SignalKind::ApMembership
    );
    assert_eq!(
        classify_signal(Some(DEVICE_INTERFACE), Some("StateChanged")),
        SignalKind::DeviceState
    );
    assert_eq!(
        classify_signal(Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")),
        SignalKind::Properties
    );
    assert_eq!(classify_signal(Some(AP_INTERFACE), Some("Bogus")), SignalKind::Other);
    assert_eq!(classify_signal(None, None), SignalKind::Other);
}

#[test]
fn command_debug_never_carries_the_password() {
    // A Debug of a command (an accidental log line, a panic message)
    // must never carry the secret.
    let command = WifiCommand::ConnectWithPassword {
        ssid: b"cafe".to_vec(),
        ap: "/ap/cafe".to_string(),
        device: "/dev/1".to_string(),
        sae: false,
        password: "s3cr3t-pass".to_string(),
    };
    let text = format!("{command:?}");
    assert!(!text.contains("s3cr3t-pass"), "the secret leaked into Debug: {text}");
    assert!(text.contains("<masked>"), "the mask marks the field: {text}");
    // The other variants stay honest Debugs.
    assert_eq!(
        format!("{:?}", WifiCommand::SetEnabled(true)),
        "SetEnabled(true)"
    );
}

#[test]
fn the_reconnect_backoff_doubles_and_caps() {
    let mut backoff = Backoff::default();
    assert_eq!(backoff.next_delay(), Duration::from_millis(250));
    assert_eq!(backoff.next_delay(), Duration::from_millis(500));
    assert_eq!(backoff.next_delay(), Duration::from_millis(1_000));
    let mut backoff = Backoff::new(Duration::from_millis(300), Duration::from_millis(700));
    assert_eq!(backoff.next_delay(), Duration::from_millis(300));
    assert_eq!(backoff.next_delay(), Duration::from_millis(600));
    assert_eq!(backoff.next_delay(), Duration::from_millis(700), "capped");
    assert_eq!(backoff.next_delay(), Duration::from_millis(700));
}

// ---- private-bus integration --------------------------------------------
//
// Every test starts its own dbus-daemon and connects by address; the
// machine's REAL system bus (and its real NM) is never touched.

struct TestBus {
    child: Child,
    address: String,
}

impl TestBus {
    fn start() -> Self {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start a private dbus-daemon");
        let stdout = child.stdout.take().expect("dbus-daemon address pipe");
        let mut address = String::new();
        BufReader::new(stdout)
            .read_line(&mut address)
            .expect("read the private bus address");
        Self { child, address: address.trim().to_string() }
    }

    fn connect(&self) -> Connection {
        BlockingBuilder::address(self.address.as_str())
            .expect("valid private bus address")
            .build()
            .expect("connect to the private bus")
    }

    /// Kills the private daemon (the test's OWN bus — the machine's
    /// real bus is never touched). The iterator on a dead socket ends:
    /// the exact disconnect shape the watcher must clear and reconnect.
    fn kill_daemon(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        self.kill_daemon();
    }
}

/// Sets one property through the standard interface, letting the
/// object server emit the real `PropertiesChanged` shape. Only VALUE
/// CHANGES are used in tests (the emitted change must wake the
/// watcher's narrow rule).
fn set_property(
    connection: &Connection,
    destination: &str,
    path: &str,
    interface: &str,
    name: &str,
    value: Value<'static>,
) {
    connection
        .call_method(
            Some(destination),
            path,
            Some(PROPERTIES_INTERFACE),
            "Set",
            &(interface, name, value),
        )
        .expect("the fake property Set succeeds");
}

/// Waits until a well-known name has an owner on the private bus (the
/// first snapshot must see it — the power suite's rule).
fn wait_for_name(connection: &Connection, name: &str) {
    let dbus = zbus::blocking::fdo::DBusProxy::new(connection).expect("bus proxy");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !dbus
        .name_has_owner(name.try_into().expect("well-known name"))
        .unwrap_or(false)
    {
        assert!(Instant::now() < deadline, "the fake {name} never became visible");
        thread::sleep(Duration::from_millis(5));
    }
}

// --- the fake NetworkManager ---------------------------------------------

/// One captured AddAndActivateConnection call: the settings dict IS
/// where the password travels, so the test reads it back from the
/// fake's side to prove delivery over D-Bus.
#[derive(Clone, Debug)]
struct CapturedAdd {
    settings: std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>,
    device: String,
    ap: String,
}

struct FakeNm {
    wireless_enabled: Arc<Mutex<bool>>,
    devices: Arc<Mutex<Vec<String>>>,
    active_connections: Arc<Mutex<Vec<String>>>,
    added: Arc<Mutex<Vec<CapturedAdd>>>,
    activated: Arc<Mutex<Vec<(String, String, String)>>>,
}

/// Serves the fake NM root at `NM_PATH` (properties the snapshot
/// reads + the two connect writes the worker performs).
#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl FakeNm {
    #[zbus(property)]
    fn wireless_enabled(&self) -> bool {
        *self.wireless_enabled.lock().unwrap()
    }

    #[zbus(property)]
    fn set_wireless_enabled(&mut self, value: bool) {
        *self.wireless_enabled.lock().unwrap() = value;
    }

    #[zbus(property)]
    fn devices(&self) -> Vec<ObjectPath<'static>> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .map(|path| ObjectPath::try_from(path.clone()).expect("static path"))
            .collect()
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<ObjectPath<'static>> {
        self.active_connections
            .lock()
            .unwrap()
            .iter()
            .map(|path| ObjectPath::try_from(path.clone()).expect("static path"))
            .collect()
    }

    #[allow(clippy::type_complexity)]
    fn add_and_activate_connection(
        &self,
        settings: std::collections::HashMap<
            String,
            std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        >,
        device: ObjectPath<'_>,
        ap: ObjectPath<'_>,
    ) -> (ObjectPath<'static>, ObjectPath<'static>) {
        self.added.lock().unwrap().push(CapturedAdd {
            settings,
            device: device.to_string(),
            ap: ap.to_string(),
        });
        // The real reply shape (the installed introspection): TWO
        // object paths — the created profile's settings path first,
        // the active connection second. (Real NM also puts the active
        // connection into ACTIVATING (1) during the call, through the
        // Active signal's installed (u state, u reason) shape; tests
        // that need it emit it via `emit_active_changed`.)
        (
            ObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/9".to_string())
                .expect("static path"),
            ObjectPath::try_from("/org/freedesktop/NetworkManager/ActiveConnection/9".to_string())
                .expect("static path"),
        )
    }

    fn activate_connection(
        &self,
        connection: ObjectPath<'_>,
        device: ObjectPath<'_>,
        ap: ObjectPath<'_>,
    ) -> ObjectPath<'static> {
        self.activated
            .lock()
            .unwrap()
            .push((connection.to_string(), device.to_string(), ap.to_string()));
        ObjectPath::try_from("/org/freedesktop/NetworkManager/ActiveConnection/8".to_string())
            .expect("static path")
    }
}

/// The settings-manager object at `NM_SETTINGS_PATH`. NM's real
/// shape (the installed introspection): its own interface
/// `org.freedesktop.NetworkManager.Settings`, NOT the root interface.
struct FakeSettings {
    connections: Arc<Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
impl FakeSettings {
    fn list_connections(&self) -> Vec<ObjectPath<'static>> {
        self.connections
            .lock()
            .unwrap()
            .iter()
            .map(|path| ObjectPath::try_from(path.clone()).expect("static path"))
            .collect()
    }
}

/// One saved profile at its settings path.
struct FakeProfile {
    settings: std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>,
    deleted: Arc<Mutex<Vec<String>>>,
    path: String,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl FakeProfile {
    #[allow(clippy::type_complexity)]
    fn get_settings(
        &self,
    ) -> std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>> {
        self.settings.clone()
    }

    fn delete(&self) {
        self.deleted.lock().unwrap().push(self.path.clone());
    }
}

/// One active connection.
struct FakeActiveConnection {
    connection: String,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl FakeActiveConnection {
    #[zbus(property)]
    fn state(&self) -> u32 {
        AC_STATE_ACTIVATED
    }

    #[zbus(property)]
    fn connection(&self) -> ObjectPath<'static> {
        ObjectPath::try_from(self.connection.clone()).expect("static path")
    }
}

/// One Wi-Fi device.
struct FakeDevice {
    disconnected: Arc<Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl FakeDevice {
    #[zbus(property)]
    fn device_type(&self) -> u32 {
        DEVICE_TYPE_WIFI
    }

    fn disconnect(&self) {
        self.disconnected
            .lock()
            .unwrap()
            .push("called".to_string());
    }
}

/// The device's wireless half (GetAccessPoints).
struct FakeWireless {
    aps: Arc<Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl FakeWireless {
    fn get_access_points(&self) -> Vec<ObjectPath<'static>> {
        self.aps
            .lock()
            .unwrap()
            .iter()
            .map(|path| ObjectPath::try_from(path.clone()).expect("static path"))
            .collect()
    }
}

/// One access point.
struct FakeAp {
    ssid: Vec<u8>,
    strength: Arc<Mutex<u8>>,
    flags: u32,
    wpa: u32,
    rsn: u32,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl FakeAp {
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        self.ssid.clone()
    }

    #[zbus(property)]
    fn strength(&self) -> u8 {
        *self.strength.lock().unwrap()
    }

    #[zbus(property)]
    fn set_strength(&mut self, value: u8) {
        *self.strength.lock().unwrap() = value;
    }

    #[zbus(property)]
    fn flags(&self) -> u32 {
        self.flags
    }

    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        self.wpa
    }

    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        self.rsn
    }
}

/// A profile's settings dict with just the wireless shape the
/// snapshot reads (secrets omitted — NM omits them too on a
/// secretless GetSettings).
fn wireless_settings(
    ssid: &[u8],
    extra: Option<(&str, Value<'static>)>,
) -> std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>> {
    let mut wireless: std::collections::HashMap<String, Value> =
        std::collections::HashMap::new();
    wireless.insert("ssid".to_string(), Value::from(ssid.to_vec()));
    let mut settings: std::collections::HashMap<
        String,
        std::collections::HashMap<String, Value>,
    > = std::collections::HashMap::new();
    settings.insert("802-11-wireless".to_string(), wireless);
    if let Some((key, value)) = extra {
        let mut entry: std::collections::HashMap<String, Value> =
            std::collections::HashMap::new();
        entry.insert(key.to_string(), value);
        settings.insert("802-11-wireless-security".to_string(), entry);
    }
    settings
        .into_iter()
        .map(|(group, entries)| {
            (
                group,
                entries
                    .into_iter()
                    .map(|(key, value)| {
                        (key, value.try_to_owned().expect("an ownable value"))
                    })
                    .collect::<std::collections::HashMap<_, _>>(),
            )
        })
        .collect()
}

/// Serves the full fake NM family and returns the pieces tests drive:
/// the radio flag, the AP path list, the captures and the daemon
/// connection (dropping it ends the served objects).
#[allow(clippy::type_complexity)]
struct FakeNmHandle {
    connection: Connection,
    wireless_enabled: Arc<Mutex<bool>>,
    aps: Arc<Mutex<Vec<String>>>,
    added: Arc<Mutex<Vec<CapturedAdd>>>,
    activated: Arc<Mutex<Vec<(String, String, String)>>>,
    deleted: Arc<Mutex<Vec<String>>>,
    disconnected: Arc<Mutex<Vec<String>>>,
    devices: Arc<Mutex<Vec<String>>>,
    active_connections: Arc<Mutex<Vec<String>>>,
    /// The settings manager's connection list (shared with the served
    /// FakeSettings object).
    connections: Arc<Mutex<Vec<String>>>,
}

const DEVICE_PATH: &str = "/org/freedesktop/NetworkManager/Devices/3";
/// Valid NM-namespaced object paths (hyphens are NOT valid D-Bus path
/// characters; the watcher's rule needs the namespace too).
const AP_CASA_WEAK: &str = "/org/freedesktop/NetworkManager/AccessPoints/1";
const AP_FREE: &str = "/org/freedesktop/NetworkManager/AccessPoints/2";
const AP_CASA_STRONG: &str = "/org/freedesktop/NetworkManager/AccessPoints/3";
const AP_UNI: &str = "/org/freedesktop/NetworkManager/AccessPoints/4";
const AP_CAFE: &str = "/org/freedesktop/NetworkManager/AccessPoints/5";

#[allow(clippy::too_many_lines)]
fn start_fake_nm(bus: &TestBus) -> FakeNmHandle {
    let connection = bus.connect();
    let wireless_enabled = Arc::new(Mutex::new(true));
    let devices = Arc::new(Mutex::new(vec![DEVICE_PATH.to_string()]));
    let active_connections = Arc::new(Mutex::new(Vec::new()));
    let added = Arc::new(Mutex::new(Vec::new()));
    let activated = Arc::new(Mutex::new(Vec::new()));
    let aps = Arc::new(Mutex::new(Vec::new()));
    let deleted = Arc::new(Mutex::new(Vec::new()));
    let disconnected = Arc::new(Mutex::new(Vec::new()));
    let connections = Arc::new(Mutex::new(Vec::new()));

    connection
        .object_server()
        .at(
            NM_PATH,
            FakeNm {
                wireless_enabled: wireless_enabled.clone(),
                devices: devices.clone(),
                active_connections: active_connections.clone(),
                added: added.clone(),
                activated: activated.clone(),
            },
        )
        .expect("serve the fake NM root");
    connection
        .object_server()
        .at(
            NM_SETTINGS_PATH,
            FakeSettings { connections: connections.clone() },
        )
        .expect("serve the fake settings manager");
    // The profile NM "materializes" for AddAndActivateConnection (the
    // path the worker learns from the AC and deletes on failure).
    connection
        .object_server()
        .at(
            "/org/freedesktop/NetworkManager/Settings/9",
            FakeProfile {
                settings: wireless_settings(b"cafe", None),
                deleted: deleted.clone(),
                path: "/org/freedesktop/NetworkManager/Settings/9".to_string(),
            },
        )
        .expect("serve the fake created profile");
    connection
        .object_server()
        .at(
            DEVICE_PATH,
            FakeDevice { disconnected: disconnected.clone() },
        )
        .expect("serve the fake device");
    connection
        .object_server()
        .at(
            DEVICE_PATH,
            FakeWireless { aps: aps.clone() },
        )
        .expect("serve the fake wireless half");

    connection
        .object_server()
        .at(
            "/org/freedesktop/NetworkManager/ActiveConnection/9",
            FakeActiveConnection {
                connection: "/org/freedesktop/NetworkManager/Settings/9".to_string(),
            },
        )
        .expect("serve the fake created AC");

    let _ = connection.request_name(NM_SERVICE);
    wait_for_name(&connection, NM_SERVICE);

    FakeNmHandle {
        connection,
        wireless_enabled,
        aps,
        added,
        activated,
        deleted,
        disconnected,
        devices,
        active_connections,
        connections,
    }
}

/// Serves one AP on the fake's connection and registers its path in
/// the device's AP list (WITHOUT emitting AccessPointAdded — tests
/// that exercise the membership path do both explicitly).
fn serve_ap(handle: &FakeNmHandle, path: &str, ssid: &[u8], strength: u8, flags: u32, wpa: u32, rsn: u32) {
    handle
        .connection
        .object_server()
        .at(
            path,
            FakeAp {
                ssid: ssid.to_vec(),
                strength: Arc::new(Mutex::new(strength)),
                flags,
                wpa,
                rsn,
            },
        )
        .expect("serve the fake AP");
    handle.aps.lock().unwrap().push(path.to_string());
}

/// Serves one saved profile and registers it in the settings manager's
/// list (the Arc the served FakeSettings object holds).
fn serve_profile(handle: &FakeNmHandle, path: &str, ssid: &[u8]) {
    handle
        .connection
        .object_server()
        .at(
            path,
            FakeProfile {
                settings: wireless_settings(ssid, None),
                deleted: handle.deleted.clone(),
                path: path.to_string(),
            },
        )
        .expect("serve the fake profile");
    handle.connections.lock().unwrap().push(path.to_string());
}

/// Emits one NM-device StateChanged from the fake (the sender the
/// watcher and worker rules match). The real shape (the installed
/// introspection) is THREE u32s: (new_state, old_state, reason) — the
/// fake pins 0 as the old state, which the decoders never read.
/// Emits one NM ActiveConnection StateChanged from the fake (the
/// sender the attempt's correlation rule listens through) — the
/// installed introspection's `(u state, u reason)` TWO-u32 shape.
fn emit_active_changed(handle: &FakeNmHandle, path: &str, state: u32, reason: u32) {
    handle
        .connection
        .emit_signal(
            None::<&str>,
            path,
            "org.freedesktop.NetworkManager.Connection.Active",
            "StateChanged",
            &(state, reason),
        )
        .expect("emit Active StateChanged");
}

fn emit_state_changed(handle: &FakeNmHandle, state: u32, reason: u32) {
    handle
        .connection
        .emit_signal(
            None::<&str>,
            DEVICE_PATH,
            DEVICE_INTERFACE,
            "StateChanged",
            &(state, 0u32, reason),
        )
        .expect("emit StateChanged");
}

// ---- snapshot reads -------------------------------------------------------

#[test]
fn the_snapshot_lists_networks_deduped_saved_and_active() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    serve_ap(&handle, AP_CASA_WEAK, b"casa", 40, 0, AP_SEC_PSK, 0);
    serve_ap(&handle, AP_CASA_STRONG, b"casa", 80, 0, AP_SEC_PSK, 0);
    serve_ap(&handle, AP_FREE, b"free", 30, 0, 0, 0);
    serve_ap(&handle, AP_UNI, b"uni", 60, AP_FLAG_PRIVACY, AP_SEC_802_1X, 0);
    // A saved profile and an activated connection ride `casa`.
    serve_profile(&handle, "/org/freedesktop/NetworkManager/Settings/1", b"casa");
    let profile = "/org/freedesktop/NetworkManager/Settings/1";
    handle
        .connection
        .object_server()
        .at(
            "/org/freedesktop/NetworkManager/ActiveConnection/1",
            FakeActiveConnection { connection: profile.to_string() },
        )
        .expect("serve the fake AC");
    handle.active_connections.lock().unwrap().push(
        "/org/freedesktop/NetworkManager/ActiveConnection/1".to_string(),
    );

    let state = read_wifi_state(&handle.connection)
        .expect("the snapshot reads")
        .expect("the fake has a Wi-Fi adapter");
    assert!(state.enabled, "the fake radio starts enabled");
    assert_eq!(state.networks.len(), 3, "casa dedups (two APs → one); free and uni ride along");
    let casa = state
        .networks
        .iter()
        .find(|entry| entry.ssid == "casa")
        .expect("casa listed");
    assert_eq!(casa.strength, 80, "the strongest AP wins");
    assert_eq!(casa.ap, AP_CASA_STRONG);
    assert!(casa.saved && casa.connected, "saved AND active flags ride");
    assert_eq!(casa.saved_path.as_deref(), Some(profile));
    let uni = state
        .networks
        .iter()
        .find(|entry| entry.ssid == "uni")
        .expect("uni listed");
    assert_eq!(uni.security, Security::Unsupported, "802.1X classified");
}

#[test]
fn a_snapshot_without_a_wifi_adapter_reads_none() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    handle.devices.lock().unwrap().clear();
    let state = read_wifi_state(&handle.connection).expect("the read succeeds");
    assert_eq!(state, None, "NM present but no Wi-Fi adapter → no controls (S4)");
}

// ---- the watcher session (mirrors `watch`'s contract) --------------------

/// One watch session against the private bus. The thread replays
/// `watch`'s exact contract — observe; on error CLEAR the stale state
/// with `State(None)` and reconnect — so the tests pin the loop's
/// observable behavior without pointing it at the machine's real
/// system bus.
struct Session {
    events: calloop::channel::Channel<WifiEvent>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Session {
    fn start(bus: &TestBus) -> Self {
        let (tx, events) = calloop::channel::channel();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = stop.clone();
        let address = bus.address.clone();
        let handle = thread::spawn(move || {
            let mut failures = 0usize;
            loop {
                if thread_stop.load(Ordering::Relaxed) || failures > 50 {
                    break;
                }
                match (
                    BlockingBuilder::address(address.as_str()).and_then(|b| b.build()),
                    // Two connections per session, exactly like
                    // `watch_once`: the iterators' bounded queue can
                    // never share a socket reader with the reads.
                    BlockingBuilder::address(address.as_str()).and_then(|b| b.build()),
                ) {
                    (Ok(signals), Ok(reads)) => {
                        let outcome = observe_connection(&signals, &reads, &tx, &thread_stop);
                        // `watch`'s contract: any session end that is
                        // not the receiver dropping first CLEARS the
                        // stale state, then reconnects.
                        if let Err(err) = outcome {
                            eprintln!("oh-shell wifi (test session): {err:#}");
                            if tx.send(WifiEvent::State(None)).is_err() {
                                break;
                            }
                            failures = 0;
                        } else {
                            break; // Ok(false): receiver dropped / stop
                        }
                    }
                    _ => {
                        failures += 1;
                        // The clear-on-error contract covers a failed
                        // RECONNECT too (the state on screen must not
                        // outlive the bus that reported it).
                        let _ = tx.send(WifiEvent::State(None));
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        Self { events, stop, handle: Some(handle) }
    }

    /// The next event within the suite's generous window; panics with
    /// the thread's state when nothing arrives (a genuine regression
    /// or a dead harness thread pays it).
    fn next(&self) -> WifiEvent {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.events.try_recv() {
                Ok(event) => return event,
                Err(std::sync::mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => panic!(
                    "no wifi event within 10s (session thread finished: {})",
                    self.handle.as_ref().map(|h| h.is_finished()).unwrap_or(true)
                ),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    panic!("wifi event channel closed")
                }
            }
        }
    }

    /// The next snapshot, skipping attempt feedback (the watcher never
    /// emits those; the skip keeps the helper future-proof).
    fn next_state(&self) -> Option<WifiState> {
        loop {
            match self.next() {
                WifiEvent::State(state) => return state,
                WifiEvent::Attempt(_) => continue,
            }
        }
    }

    /// Raises the stop flag WITHOUT joining: the observer only sees it
    /// between signals, so the test first raises the flag, then pokes
    /// the fake with a rule-matching signal, then joins. A flag set
    /// after the observer re-blocked would deadlock the join forever
    /// (the narrow rule delivers nothing else).
    fn raise_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    fn stop(&mut self) {
        self.raise_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn the_watcher_snapshots_then_follows_radio_and_scan_changes() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    serve_ap(&handle, AP_FREE, b"free", 30, 0, 0, 0);
    let mut session = Session::start(&bus);

    // Initial snapshot.
    let first = session.next_state().expect("the fake adapter snapshots");
    assert!(first.enabled);
    assert_eq!(first.networks.len(), 1);

    // A radio toggle rides the real PropertiesChanged shape.
    set_property(
        &handle.connection,
        NM_SERVICE,
        NM_PATH,
        NM_INTERFACE,
        "WirelessEnabled",
        Value::from(false),
    );
    let toggled = session.next_state().expect("the toggle snapshots");
    assert!(!toggled.enabled, "the radio echo is reflected (S4)");

    // A scan change: new AP served + the real membership signal.
    serve_ap(&handle, AP_CAFE, b"cafe", 70, 0, AP_SEC_PSK, 0);
    handle
        .connection
        .emit_signal(
            None::<&str>,
            DEVICE_PATH,
            WIRELESS_INTERFACE,
            "AccessPointAdded",
            &(ObjectPath::try_from(AP_CAFE.to_string()).expect("path"),),
        )
        .expect("emit AccessPointAdded");
    let scanned = session.next_state().expect("the scan snapshots");
    assert!(
        scanned.networks.iter().any(|entry| entry.ssid == "cafe"),
        "the new network appears through the signal"
    );

    // An AP strength echo re-snapshots (live signal bars).
    set_property(
        &handle.connection,
        NM_SERVICE,
        AP_CAFE,
        AP_INTERFACE,
        "Strength",
        Value::from(20u8),
    );
    let rescanned = session.next_state().expect("the strength echo snapshots");
    let cafe = rescanned
        .networks
        .iter()
        .find(|entry| entry.ssid == "cafe")
        .expect("cafe still listed");
    assert_eq!(cafe.strength, 20, "live strength, not a stale guess");

    // The stop flag only takes effect between signals: raise it
    // FIRST, then poke the fake with a rule-matching echo — otherwise
    // the observer re-blocks before the flag is up and the join below
    // would wait forever (the narrow rule delivers nothing else).
    session.raise_stop();
    set_property(
        &handle.connection,
        NM_SERVICE,
        NM_PATH,
        NM_INTERFACE,
        "WirelessEnabled",
        Value::from(true),
    );
    let _ = session.next_state(); // the poke's own echo
    session.stop();
    drop(handle);
}

#[test]
fn a_dead_bus_clears_the_stale_state_and_reconnect_loop_ends_cleanly() {
    // The T1 review's second defect, pinned: an ended iterator is a
    // DISCONNECT — the stale snapshot must clear (`State(None)`) and
    // the watcher must keep its contract, never report success.
    let mut bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    serve_ap(&handle, AP_FREE, b"free", 30, 0, 0, 0);
    let mut session = Session::start(&bus);
    assert!(
        session.next_state().is_some(),
        "the fake snapshots before the bus dies"
    );
    // Kill the test's OWN daemon: the socket breaks, the iterator
    // ends, the session must clear and retry.
    bus.kill_daemon();
    let cleared = session.next_state();
    assert_eq!(cleared, None, "stale state cleared after the disconnect");
    session.stop();
}

#[test]
fn the_watcher_ends_when_the_receiver_drops() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let (tx, events) = calloop::channel::channel();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = stop.clone();
    let address = bus.address.clone();
    let handle_thread = thread::spawn(move || {
        let signals = BlockingBuilder::address(address.as_str()).and_then(|b| b.build());
        let reads = BlockingBuilder::address(address.as_str()).and_then(|b| b.build());
        if let (Ok(signals), Ok(reads)) = (signals, reads) {
            let _ = observe_connection(&signals, &reads, &tx, &thread_stop);
        }
    });
    // Let it snapshot, then drop the receiver: a REAL change unblocks
    // the narrow-rule read so the failed send is actually observed.
    thread::sleep(Duration::from_millis(200));
    drop(events);
    set_property(
        &handle.connection,
        NM_SERVICE,
        NM_PATH,
        NM_INTERFACE,
        "WirelessEnabled",
        Value::from(false),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle_thread.is_finished() == false && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(handle_thread.is_finished(), "the watcher ends when the receiver drops");
}

// ---- the write half -------------------------------------------------------

/// Runs the command worker against the private bus. `connect` builds
/// every bus connection the worker opens (main + per-attempt wait),
/// mirroring `serve_commands`'s loop exactly.
fn run_worker(
    bus: &TestBus,
) -> (
    std::sync::mpsc::Sender<WifiCommand>,
    Arc<Mutex<Vec<WifiEvent>>>,
    thread::JoinHandle<()>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (feedback_tx, feedback_rx) = calloop::channel::channel();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_handle = seen.clone();
    let feedback_pump = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            match feedback_rx.try_recv() {
                Ok(event) => seen_handle.lock().unwrap().push(event),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
    });
    let address = bus.address.clone();
    let worker = thread::spawn(move || {
        serve_with(
            move || {
                BlockingBuilder::address(address.as_str())
                    .and_then(|b| b.build())
                    .map_err(Into::into)
            },
            rx,
            feedback_tx,
        );
    });
    // `feedback_pump` ends when the worker drops its feedback sender
    // (after the commands stop); assertions below waited for their
    // events already, so the handle is not joined here.
    let _ = feedback_pump;
    (tx, seen, worker)
}

fn attempts(seen: &Arc<Mutex<Vec<WifiEvent>>>) -> Vec<AttemptState> {
    seen.lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            WifiEvent::Attempt(attempt) => Some(attempt.clone()),
            WifiEvent::State(_) => None,
        })
        .collect()
}

#[test]
fn connect_with_password_delivers_the_psk_over_dbus_only() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let (tx, seen, worker) = run_worker(&bus);

    tx.send(WifiCommand::ConnectWithPassword {
        ssid: b"cafe".to_vec(),
        ap: AP_CAFE.to_string(),
        device: DEVICE_PATH.to_string(),
        sae: false,
        password: "s3cr3t-pass".to_string(),
    })
    .expect("send the command");
    // The fake's answer path: it accepts the activation, then the
    // device FAILS with the secrets reason (the wrong-password shape).
    thread::sleep(Duration::from_millis(100));
    {
        let added = handle.added.lock().unwrap();
        assert_eq!(added.len(), 1, "one AddAndActivateConnection");
        let security = added[0]
            .settings
            .get("802-11-wireless-security")
            .expect("the security group rides the D-Bus body");
        let psk = security
            .get("psk")
            .expect("the psk rides the D-Bus body")
            .downcast_ref::<String>()
            .expect("a string psk");
        assert_eq!(psk, "s3cr3t-pass", "the password reached NM over D-Bus");
        assert_eq!(
            added[0].settings["connection"]["type"].downcast_ref::<String>().unwrap(),
            "802-11-wireless"
        );
        assert_eq!(
            security
                .get("key-mgmt")
                .expect("key management chosen")
                .downcast_ref::<String>()
                .unwrap(),
            "wpa-psk"
        );
    }
    emit_state_changed(&handle, DEVICE_STATE_FAILED, REASON_NO_SECRETS);
    let deadline = Instant::now() + Duration::from_secs(5);
    let terminal = |seen: &Arc<Mutex<Vec<WifiEvent>>>| {
        attempts(seen)
            .iter()
            .any(|attempt| !matches!(attempt.phase, AttemptPhase::InProgress))
    };
    while !terminal(&seen) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let list = attempts(&seen);
    assert_eq!(list.len(), 2, "InProgress then the outcome");
    assert_eq!(list[0].phase, AttemptPhase::InProgress, "the panel's Connecting… first");
    assert_eq!(list[0].ssid, "cafe");
    assert_eq!(
        list[1].phase,
        AttemptPhase::Failed(AttemptFailure::SecretsRejected),
        "reason 7 shows the refused-secrets shape (worded as 'check the password')"
    );
    // A FAILED attempt on a profile the shell JUST created deletes the
    // profile again — no broken saved network left behind.
    let deleted = handle.deleted.lock().unwrap();
    assert!(
        deleted.contains(&"/org/freedesktop/NetworkManager/Settings/9".to_string()),
        "the created profile was cleaned up: {deleted:?}"
    );

    drop(tx);
    let _ = worker.join();
}

#[test]
fn a_succeeded_attempt_reports_success_and_keeps_its_profile() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let (tx, seen, worker) = run_worker(&bus);

    tx.send(WifiCommand::ConnectWithPassword {
        ssid: b"cafe".to_vec(),
        ap: AP_CAFE.to_string(),
        device: DEVICE_PATH.to_string(),
        sae: true,
        password: "s3cr3t-pass".to_string(),
    })
    .expect("send the command");
    thread::sleep(Duration::from_millis(100));
    // SAE picks the sae key management; the device ACTIVATES.
    assert_eq!(
        handle.added.lock().unwrap()[0].settings["802-11-wireless-security"]["key-mgmt"]
            .downcast_ref::<String>()
            .unwrap(),
        "sae"
    );
    emit_state_changed(&handle, DEVICE_STATE_ACTIVATED, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !attempts(&seen)
        .iter()
        .any(|attempt| !matches!(attempt.phase, AttemptPhase::InProgress))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(5));
    }
    let list = attempts(&seen);
    assert_eq!(list.len(), 2, "InProgress then the outcome");
    assert_eq!(list[0].phase, AttemptPhase::InProgress);
    assert_eq!(list[1].phase, AttemptPhase::Succeeded, "NM's own signal closes the attempt");
    assert!(
        handle.deleted.lock().unwrap().is_empty(),
        "a successful attempt keeps its profile"
    );

    drop(tx);
    let _ = worker.join();
}

#[test]
fn connecting_a_saved_network_activates_its_profile_and_open_ones_add_minimal_settings() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let (tx, _seen, worker) = run_worker(&bus);

    // Saved: the profile's settings path is the activate target.
    tx.send(WifiCommand::Connect {
        ssid: b"casa".to_vec(),
        ap: AP_CASA_STRONG.to_string(),
        device: DEVICE_PATH.to_string(),
        saved_path: Some("/org/freedesktop/NetworkManager/Settings/1".to_string()),
    })
    .expect("send the command");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        handle.activated.lock().unwrap().as_slice(),
        [(
            "/org/freedesktop/NetworkManager/Settings/1".to_string(),
            DEVICE_PATH.to_string(),
            AP_CASA_STRONG.to_string()
        )],
        "the saved profile activates with its device and AP"
    );
    assert!(handle.added.lock().unwrap().is_empty(), "no profile is invented");

    // Release the first command's activation wait (NM's own truth).
    emit_state_changed(&handle, DEVICE_STATE_ACTIVATED, 0);
    thread::sleep(Duration::from_millis(150));

    // Open NEW: minimal settings, no secrets group at all.
    tx.send(WifiCommand::Connect {
        ssid: b"free".to_vec(),
        ap: AP_FREE.to_string(),
        device: DEVICE_PATH.to_string(),
        saved_path: None,
    })
    .expect("send the command");
    thread::sleep(Duration::from_millis(100));
    let added = handle.added.lock().unwrap();
    assert_eq!(added.len(), 1, "the open network adds a minimal profile");
    let settings = &added[0].settings;
    assert!(
        !settings.contains_key("802-11-wireless-security"),
        "an open network carries no secrets group"
    );
    let ssid = settings["802-11-wireless"]["ssid"]
        .downcast_ref::<zbus::zvariant::Array>()
        .map(|array| {
            array
                .iter()
                .filter_map(|byte| byte.downcast_ref::<u8>().ok())
                .collect::<Vec<u8>>()
        })
        .expect("ay ssid");
    assert_eq!(ssid, b"free");

    // Release the second command's activation wait so the worker can
    // end with its sender (a blocked iterator would hang the join).
    emit_state_changed(&handle, DEVICE_STATE_ACTIVATED, 0);

    drop(tx);
    let _ = worker.join();
}

#[test]
fn toggle_and_disconnect_reach_their_writes() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let (tx, _seen, worker) = run_worker(&bus);

    tx.send(WifiCommand::SetEnabled(false)).expect("send the toggle");
    thread::sleep(Duration::from_millis(100));
    assert!(!*handle.wireless_enabled.lock().unwrap(), "the radio flag flipped");

    tx.send(WifiCommand::Disconnect { device: DEVICE_PATH.to_string() })
        .expect("send the disconnect");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(handle.disconnected.lock().unwrap().len(), 1, "Device.Disconnect ran");

    drop(tx);
    let _ = worker.join();
}

#[test]
fn the_attempt_subscribes_before_activating_and_reports_the_outcome() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let address = bus.address.clone();
    let fake = handle.connection.clone();
    // F7 pinned: the activation's FIRST action emits the outcome
    // signal (plus two progress states) — the wait can only report it
    // if the rule was subscribed before `activate` ran. Progress
    // states pass; the first terminal state wins.
    let ac_path = "/org/freedesktop/NetworkManager/ActiveConnection/9";
    let (activated, phase) = observed_attempt(
        &move || {
            BlockingBuilder::address(address.as_str())
                .and_then(|b| b.build())
                .map_err(Into::into)
        },
        DEVICE_PATH,
        Duration::from_secs(5),
        || {
            // The installed shapes: Device.StateChanged is (u,u,u);
            // Connection.Active.StateChanged is (u,u). Both carry the
            // outcome; either alone must close the attempt.
            for (state, reason) in [(50u32, 0u32), (60u32, 0u32), (DEVICE_STATE_ACTIVATED, 0u32)] {
                fake.emit_signal(
                    None::<&str>,
                    DEVICE_PATH,
                    DEVICE_INTERFACE,
                    "StateChanged",
                    &(state, 0u32, reason),
                )
                .expect("emit StateChanged");
            }
            fake.emit_signal(
                None::<&str>,
                ac_path,
                "org.freedesktop.NetworkManager.Connection.Active",
                "StateChanged",
                &(AC_STATE_ACTIVATED, 0u32),
            )
            .expect("emit Active StateChanged");
            (Ok(()), Some(ac_path.to_string()))
        },
    );
    assert!(activated.is_ok(), "the activation itself succeeded");
    assert_eq!(phase, Some(AttemptPhase::Succeeded), "the signal emitted during the activation was seen — subscribed first");
}

#[test]
fn the_attempt_maps_a_failed_signal_to_refused_secrets() {
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let address = bus.address.clone();
    let fake = handle.connection.clone();
    // The full uuu shape (new, old, reason): the decoder must read the
    // state from the FIRST u32 and the reason from the THIRD.
    let ac_path = "/org/freedesktop/NetworkManager/ActiveConnection/9";
    let (_activated, phase) = observed_attempt(
        &move || {
            BlockingBuilder::address(address.as_str())
                .and_then(|b| b.build())
                .map_err(Into::into)
        },
        DEVICE_PATH,
        Duration::from_secs(5),
        || {
            fake.emit_signal(
                None::<&str>,
                DEVICE_PATH,
                DEVICE_INTERFACE,
                "StateChanged",
                &(DEVICE_STATE_FAILED, 60u32, REASON_NO_SECRETS),
            )
            .expect("emit StateChanged");
            (Ok(()), Some(ac_path.to_string()))
        },
    );
    assert_eq!(
        phase,
        Some(AttemptPhase::Failed(AttemptFailure::SecretsRejected)),
        "reason 7 (third u32) reads as refused secrets, never a certain wrong password"
    );
}

#[test]
fn the_attempt_correlates_with_its_own_active_connection() {
    // The correlation anchor: the ActiveConnection path the activation
    // reply returned. Its installed StateChanged shape is TWO u32s
    // (state, reason) — an activation that DEACTIVATES without ever
    // activating is THIS attempt's confirmed failure; one that reaches
    // ACTIVATED is this attempt's success. No device signal needed.
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let address = bus.address.clone();
    let fake = handle.connection.clone();
    let ac_path = "/org/freedesktop/NetworkManager/ActiveConnection/9";
    let (_activated, phase) = observed_attempt(
        &move || {
            BlockingBuilder::address(address.as_str())
                .and_then(|b| b.build())
                .map_err(Into::into)
        },
        DEVICE_PATH,
        Duration::from_secs(5),
        || {
            // The signal comes AFTER the activation reply returns (the
            // wait's own listening window), like a real NM failure that
            // needs seconds to conclude.
            let fake = fake.clone();
            let ac = ac_path.to_string();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                fake.emit_signal(
                    None::<&str>,
                    ac,
                    "org.freedesktop.NetworkManager.Connection.Active",
                    "StateChanged",
                    &(AC_STATE_DEACTIVATED, 3u32),
                )
                .expect("emit Active StateChanged");
            });
            (Ok(()), Some(ac_path.to_string()))
        },
    );
    assert_eq!(
        phase,
        Some(AttemptPhase::Failed(AttemptFailure::Other)),
        "this attempt's active connection deactivating without activating is a confirmed failure"
    );
}

#[test]
fn a_timeout_verdict_is_unconfirmed_and_no_failure() {
    // The deadline passing is NOT a confirmed failure: the phase must
    // be TimedOut — the caller deletes nothing on it.
    let bus = TestBus::start();
    let _handle = start_fake_nm(&bus);
    let address = bus.address.clone();
    let started = Instant::now();
    let (activated, phase) = observed_attempt(
        &move || {
            BlockingBuilder::address(address.as_str())
                .and_then(|b| b.build())
                .map_err(Into::into)
        },
        DEVICE_PATH,
        Duration::from_millis(250),
        || (Ok(()), Some("/org/freedesktop/NetworkManager/ActiveConnection/9".to_string())),
    );
    assert!(activated.is_ok());
    assert_eq!(phase, Some(AttemptPhase::TimedOut), "a timeout is never a Failed verdict");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the deadline short-circuits the wait"
    );
}

#[test]
fn a_synchronous_activation_error_verdicts_at_once() {
    // NM refused the call: there is no activation to observe, so the
    // wait must be skipped and the phase stays unobserved (no cleanup).
    let bus = TestBus::start();
    let _handle = start_fake_nm(&bus);
    let address = bus.address.clone();
    let started = Instant::now();
    let (activated, phase) = observed_attempt(
        &move || {
            BlockingBuilder::address(address.as_str())
                .and_then(|b| b.build())
                .map_err(Into::into)
        },
        DEVICE_PATH,
        Duration::from_secs(45),
        || -> (anyhow::Result<()>, Option<String>) {
            let err: anyhow::Error = anyhow::anyhow!("NM refused the call");
            (Err(err), None)
        },
    );
    assert!(activated.is_err(), "the refusal rides back to the worker");
    assert_eq!(phase, None, "a refused call is unobserved, never a signal verdict");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a synchronous error reports at once — the 45s wait never runs"
    );
}

#[test]
fn the_fake_matches_the_installed_active_signal_shape() {
    // Fakes must match /usr/share/dbus-1/interfaces: the fake's Active
    // signal rides `org.freedesktop.NetworkManager.Connection.Active`
    // with a (u state, u reason) TWO-u32 body on the ActiveConnection
    // path — the shape this attempt's correlation rule decodes.
    let bus = TestBus::start();
    let handle = start_fake_nm(&bus);
    let listener = BlockingBuilder::address(bus.address.as_str())
        .and_then(|b| b.build())
        .expect("listener connection");
    let mut signals = zbus::blocking::MessageIterator::for_match_rule(
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(NM_SERVICE)
            .expect("well-known sender")
            .interface("org.freedesktop.NetworkManager.Connection.Active")
            .expect("interface")
            .member("StateChanged")
            .expect("member")
            .path("/org/freedesktop/NetworkManager/ActiveConnection/9")
            .expect("path")
            .build(),
        &listener,
        Some(8),
    )
    .expect("subscribe the Active rule");
    emit_active_changed(
        &handle,
        "/org/freedesktop/NetworkManager/ActiveConnection/9",
        1,
        0,
    );
    let message = signals
        .next()
        .expect("the Active signal through the rule")
        .expect("a signal message");
    let (state, reason) = message
        .body()
        .deserialize::<(u32, u32)>()
        .expect("the installed (u,u) Active shape");
    assert_eq!(state, 1, "ACTIVATING during the call");
    let _ = reason;
    let _ = listener.close();
}

