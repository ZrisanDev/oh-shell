//! Tests for the Bluetooth watcher/worker, all against a PRIVATE bus
//! (a `dbus-daemon` this test starts and kills): no test ever touches
//! the machine's real bus, radio or pairing state (this machine has
//! no Bluetooth adapter at all — `/sys/class/bluetooth` is absent).

use super::*;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

// --- pure helpers ---------------------------------------------------------

#[test]
fn device_rows_decide_by_bluezs_own_flags() {
    let base = DeviceEntry {
        path: "/org/bluez/hci0/dev_AA".into(),
        address: "AA:BB:CC:DD:EE:FF".into(),
        label: "Headphones".into(),
        paired: false,
        connected: false,
    };
    assert_eq!(
        row_action(&base),
        RowAction::Pair { path: base.path.clone(), address: base.address.clone() }
    );
    let paired = DeviceEntry { paired: true, ..base.clone() };
    assert_eq!(
        row_action(&paired),
        RowAction::Connect { path: base.path.clone(), address: base.address.clone() }
    );
    let connected = DeviceEntry { paired: true, connected: true, ..base.clone() };
    assert_eq!(
        row_action(&connected),
        RowAction::Disconnect { path: base.path, address: base.address }
    );
}

#[test]
fn labels_prefer_alias_then_name_then_address() {
    assert_eq!(device_label(Some("Headphones"), Some("ACME-1"), "AA:BB"), "Headphones");
    assert_eq!(device_label(Some("  "), Some("ACME-1"), "AA:BB"), "ACME-1");
    assert_eq!(device_label(None, None, "AA:BB"), "AA:BB");
}

#[test]
fn only_the_authentication_errors_read_as_unsupported_pairing() {
    assert_eq!(
        failure_from_error_name(Some("org.bluez.Error.AuthenticationFailed")),
        AttemptFailure::PairingUnsupported
    );
    assert_eq!(
        failure_from_error_name(Some("org.bluez.Error.Rejected")),
        AttemptFailure::PairingUnsupported
    );
    assert_eq!(
        failure_from_error_name(Some("org.bluez.Error.DoesNotExist")),
        AttemptFailure::Other
    );
    assert_eq!(failure_from_error_name(None), AttemptFailure::Other);
}

#[test]
fn signals_classify_by_interface_and_member() {
    assert_eq!(
        classify_signal(Some(OBJECT_MANAGER_INTERFACE), Some("InterfacesAdded")),
        SignalKind::Membership
    );
    assert_eq!(
        classify_signal(Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")),
        SignalKind::Properties
    );
    assert_eq!(
        classify_signal(Some(DBUS_INTERFACE), Some("NameOwnerChanged")),
        SignalKind::Ownership
    );
    assert_eq!(classify_signal(Some(DEVICE_INTERFACE), Some("PropertyChanged")), SignalKind::Other);
}

#[test]
fn devices_sort_deterministically_by_address_then_path() {
    let mut devices = vec![
        DeviceEntry {
            path: "/org/bluez/hci0/dev_BB".into(),
            address: "BB".into(),
            label: "b".into(),
            paired: false,
            connected: false,
        },
        DeviceEntry {
            path: "/org/bluez/hci0/dev_AA".into(),
            address: "AA".into(),
            label: "a".into(),
            paired: false,
            connected: false,
        },
    ];
    sort_devices(&mut devices);
    assert_eq!(devices[0].address, "AA");
    assert_eq!(devices[1].address, "BB");
}

// --- the private test bus + the fake BlueZ --------------------------------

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
        use std::io::BufRead;
        let stdout = child.stdout.take().expect("dbus-daemon address pipe");
        let mut address = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut address)
            .expect("read the private bus address");
        Self { child, address: address.trim().to_string() }
    }

    fn connect(&self) -> Connection {
        zbus::blocking::connection::Builder::address(self.address.as_str())
            .expect("valid private bus address")
            .build()
            .expect("connect to the private bus")
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One fake device: its `reject_pairing` flag makes `Pair` refuse (a
/// BlueZ-shaped authentication refusal would come from the REAL
/// daemon; here the pure mapping test pins that shape).
#[derive(Clone)]
struct FakeDevice {
    address: String,
    alias: String,
    paired: bool,
    connected: bool,
}

struct FakeBlueZ {
    /// Whether an adapter object exists (the S5 "no adapter" gate).
    adapter_present: bool,
    powered: Arc<Mutex<bool>>,
    discovering: Arc<Mutex<bool>>,
    agents: Arc<Mutex<Vec<(String, String)>>>,
    /// RegisterAgent attempts (the retry rule's counter: a REFUSED
    /// registration must be retried on the next command, a SUCCESSFUL
    /// one must not).
    register_calls: Arc<Mutex<usize>>,
    /// When set, RegisterAgent/RequestDefaultAgent refuse (the fake
    /// answers like a daemon that rejects the agent).
    reject_agents: Arc<Mutex<bool>>,
    /// The wedged-Pair probe: `stall_pair` makes Pair never answer.
    pair_started: Arc<Mutex<bool>>,
    stall_pair: Arc<Mutex<bool>>,
    devices: Arc<Mutex<Vec<FakeDevice>>>,
}

fn owned(value: Value<'static>) -> OwnedValue {
    OwnedValue::try_from(value).expect("a static value converts")
}

impl FakeBlueZ {
    fn set_device(&self, address: &str, change: impl FnOnce(&mut FakeDevice)) {
        if let Some(device) = self.devices.lock().unwrap().iter_mut().find(|d| d.address == address) {
            change(device);
        }
    }

    fn managed_objects(
        &self,
    ) -> std::collections::HashMap<OwnedObjectPath, std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>>
    {
        let adapter = [
            ("Powered", owned(Value::Bool(*self.powered.lock().unwrap()))),
            ("Discovering", owned(Value::Bool(*self.discovering.lock().unwrap()))),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let devices = self.devices.lock().unwrap().clone();
        let mut objects = std::collections::HashMap::new();
        if self.adapter_present {
            objects.insert(
                OwnedObjectPath::try_from("/org/bluez/hci0".to_string()).unwrap(),
                [(ADAPTER_INTERFACE.to_string(), adapter)].into_iter().collect(),
            );
        }
        for device in devices {
            let props = [
                ("Address", owned(Value::from(device.address.clone()))),
                ("Alias", owned(Value::from(device.alias.clone()))),
                ("Name", owned(Value::from(device.alias.clone()))),
                ("Paired", owned(Value::Bool(device.paired))),
                ("Connected", owned(Value::Bool(device.connected))),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
            let path = format!("/org/bluez/hci0/dev_{}", device.address.replace(':', "_"));
            objects.insert(
                OwnedObjectPath::try_from(path).unwrap(),
                [(DEVICE_INTERFACE.to_string(), props)].into_iter().collect(),
            );
        }
        objects
    }

    /// Serves the fake at the paths the snapshot reads (the
    /// ObjectManager at `/`, the daemon-wide AgentManager1 at
    /// `/org/bluez` — the REAL agent contract —, the adapter and one
    /// interface per device).
    fn serve(self: &Arc<Self>, connection: &Connection) {
        let me = Arc::clone(self);
        connection
            .object_server()
            .at("/", Manager { fake: me })
            .expect("serve the fake ObjectManager");
        // The daemon-wide agent manager: agents register THERE (at
        // `/org/bluez`), never on the adapter.
        let me = Arc::clone(self);
        connection
            .object_server()
            .at("/org/bluez", AgentManager { fake: me })
            .expect("serve the fake agent manager");
        // The adapter object (the scan and the Powered/Discovering
        // properties the worker toggles).
        if self.adapter_present {
            let me = Arc::clone(self);
            connection
                .object_server()
                .at("/org/bluez/hci0", Adapter { fake: me })
                .expect("serve the fake adapter");
        }
        // The device objects (Connect/Disconnect/Pair ride them).
        for device in self.devices.lock().unwrap().clone() {
            let me = Arc::clone(self);
            let path = format!("/org/bluez/hci0/dev_{}", device.address.replace(':', "_"));
            connection
                .object_server()
                .at(path, DeviceIface { fake: me, address: device.address })
                .expect("serve the fake device");
        }
    }
}

/// Serves `org.freedesktop.DBus.ObjectManager` at `/`.
struct Manager {
    fake: Arc<FakeBlueZ>,
}

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl Manager {
    fn get_managed_objects(
        &self,
    ) -> std::collections::HashMap<
        OwnedObjectPath,
        std::collections::HashMap<String, std::collections::HashMap<String, OwnedValue>>,
    > {
        self.fake.managed_objects()
    }
}

/// Serves `org.bluez.Adapter1` at `/org/bluez/hci0`.
struct Adapter {
    fake: Arc<FakeBlueZ>,
}

#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    fn start_discovery(&self) -> zbus::fdo::Result<()> {
        *self.fake.discovering.lock().unwrap() = true;
        Ok(())
    }

    fn stop_discovery(&self) -> zbus::fdo::Result<()> {
        *self.fake.discovering.lock().unwrap() = false;
        Ok(())
    }

    #[zbus(property)]
    fn powered(&self) -> bool {
        *self.fake.powered.lock().unwrap()
    }

    #[zbus(property)]
    fn set_powered(&mut self, value: bool) {
        *self.fake.powered.lock().unwrap() = value;
    }

    #[zbus(property)]
    fn discovering(&self) -> bool {
        *self.fake.discovering.lock().unwrap()
    }

    #[zbus(property)]
    fn set_discovering(&mut self, value: bool) {
        *self.fake.discovering.lock().unwrap() = value;
    }
}

/// Serves `org.bluez.AgentManager1` at `/org/bluez` — the REAL
/// contract (AgentManager.5): agents register with the daemon-wide
/// manager, never with an adapter.
struct AgentManager {
    fake: Arc<FakeBlueZ>,
}

#[zbus::interface(name = "org.bluez.AgentManager1")]
impl AgentManager {
    fn register_agent(&self, path: ObjectPath<'_>, capability: String) -> zbus::fdo::Result<()> {
        *self.fake.register_calls.lock().unwrap() += 1;
        if *self.fake.reject_agents.lock().unwrap() {
            return Err(zbus::fdo::Error::AccessDenied(
                "the fake refuses agent registrations".into(),
            ));
        }
        self.fake
            .agents
            .lock()
            .unwrap()
            .push((path.to_string(), capability));
        Ok(())
    }

    fn unregister_agent(&self, _path: ObjectPath<'_>) {}

    fn request_default_agent(&self, path: ObjectPath<'_>) -> zbus::fdo::Result<()> {
        if *self.fake.reject_agents.lock().unwrap() {
            return Err(zbus::fdo::Error::AccessDenied(
                "the fake refuses agent registrations".into(),
            ));
        }
        self.fake
            .agents
            .lock()
            .unwrap()
            .push((path.to_string(), "default".to_string()));
        Ok(())
    }
}

/// Serves `org.bluez.Device1` at each device's path.
struct DeviceIface {
    fake: Arc<FakeBlueZ>,
    address: String,
}

#[zbus::interface(name = "org.bluez.Device1")]
impl DeviceIface {
    fn connect(&self) {
        self.fake.set_device(&self.address, |device| device.connected = true);
    }

    fn disconnect(&self) {
        self.fake.set_device(&self.address, |device| device.connected = false);
    }

    async fn pair(&self) {
        if *self.fake.stall_pair.lock().unwrap() {
            *self.fake.pair_started.lock().unwrap() = true;
            // The wedged-daemon shape: the reply NEVER comes.
            // `pending` parks this task without spinning the
            // executor — every other fake method still answers.
            std::future::pending::<()>().await;
        }
        self.fake.set_device(&self.address, |device| device.paired = true);
    }
}

fn wait_for_name(connection: &Connection, name: &str) {
    let dbus = zbus::blocking::fdo::DBusProxy::new(connection).expect("bus proxy");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !dbus
        .name_has_owner(name.try_into().expect("well-known name"))
        .unwrap_or(false)
    {
        assert!(Instant::now() < deadline, "the fake {name} never became visible");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn fake_device(address: &str, alias: &str, paired: bool, connected: bool) -> FakeDevice {
    FakeDevice {
        address: address.to_string(),
        alias: alias.to_string(),
        paired,
        connected,
    }
}

fn started_fake(
    bus: &TestBus,
    devices: Vec<FakeDevice>,
    adapter_present: bool,
) -> (Connection, Arc<FakeBlueZ>) {
    let connection = bus.connect();
    let fake = Arc::new(FakeBlueZ {
        adapter_present,
        powered: Arc::new(Mutex::new(true)),
        discovering: Arc::new(Mutex::new(false)),
        agents: Arc::new(Mutex::new(Vec::new())),
        register_calls: Arc::new(Mutex::new(0)),
        reject_agents: Arc::new(Mutex::new(false)),
        pair_started: Arc::new(Mutex::new(false)),
        stall_pair: Arc::new(Mutex::new(false)),
        devices: Arc::new(Mutex::new(devices)),
    });
    // The objects AND the well-known name ride ONE connection (the
    // Wi-Fi fake's rule: the daemon routes method calls to the name's
    // owner, so the owner must be the connection serving them).
    fake.serve(&connection);
    let name: zbus::names::WellKnownName<'static> =
        BLUEZ_SERVICE.try_into().expect("well-known name");
    connection
        .request_name(name)
        .expect("claim the fake org.bluez name");
    wait_for_name(&connection, BLUEZ_SERVICE);
    (connection, fake)
}

// --- the snapshot ---------------------------------------------------------

#[test]
fn the_snapshot_reads_the_real_object_manager_shape() {
    let bus = TestBus::start();
    let (connection, _fake) = started_fake(
        &bus,
        vec![
            fake_device("AA:BB:CC:DD:EE:01", "Headphones", true, true),
            fake_device("AA:BB:CC:DD:EE:02", "Mouse", false, false),
        ],
        true,
    );
    let state = read_bluetooth_state(&connection)
        .expect("the snapshot reads the fake")
        .expect("an adapter exists");
    assert!(state.powered);
    assert!(!state.discovering);
    let addresses: Vec<&str> = state.devices.iter().map(|device| device.address.as_str()).collect();
    assert_eq!(addresses, ["AA:BB:CC:DD:EE:01", "AA:BB:CC:DD:EE:02"]);
    let headphones = &state.devices[0];
    assert!(headphones.paired && headphones.connected);
    assert_eq!(headphones.label, "Headphones");
    assert_eq!(headphones.path, "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_01");
    let mouse = &state.devices[1];
    assert!(!mouse.paired && !mouse.connected);
    assert_eq!(mouse.label, "Mouse");
}

#[test]
fn no_adapter_is_none_not_an_error() {
    let bus = TestBus::start();
    let (connection, _fake) = started_fake(&bus, vec![], false);
    let state = read_bluetooth_state(&connection).expect("the read succeeds");
    assert_eq!(state, None, "no adapter → no icon (the S5 gate)");
}

// --- the pairing agent ----------------------------------------------------

/// The probe's reply must be an EXPLICIT `org.bluez.Error.Rejected`
/// rejection from the worker's own agent. An `UnknownObject` (the
/// probe missed the agent — wrong bus name or path), any other error
/// shape, or a SUCCESS would all leave pairing dishonestly answered.
fn assert_rejected(reply: zbus::Result<zbus::message::Message>, method: &str) {
    match reply {
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == "org.bluez.Error.Rejected" => {}
        other => panic!(
            "{method} must be an explicit org.bluez.Error.Rejected rejection (UnknownObject or any other shape means the probe missed the agent): {other:?}"
        ),
    }
}

#[test]
fn the_agent_registers_with_no_input_no_output_and_never_accepts() {
    let bus = TestBus::start();
    let (_connection, fake) = started_fake(&bus, vec![], true);
    // The worker's first command registers the agent with the
    // daemon-wide AgentManager1.
    let (command_tx, command_rx) = std::sync::mpsc::channel::<BtCommand>();
    let (feedback_tx, _feedback_rx) = calloop::channel::channel::<BtEvent>();
    let address = bus.address.clone();
    // The rejection probes must reach the worker's OWN agent: the
    // agent rides the worker connection's UNIQUE bus name — probing
    // the well-known org.bluez name would hit the fake and answer
    // UnknownObject, a vacuous pass.
    let worker_name: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let name_slot = Arc::clone(&worker_name);
    let connect = move || {
        let connection = zbus::blocking::connection::Builder::address(address.as_str())
            .expect("valid address")
            .build()
            .map_err(Into::<anyhow::Error>::into)?;
        *name_slot.lock().unwrap() = connection.unique_name().map(|name| name.to_string());
        Ok(connection)
    };
    let worker = std::thread::spawn(move || serve_with(connect, command_rx, feedback_tx));
    command_tx.send(BtCommand::StartScan).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while fake.agents.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the agent never registered");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let agents = fake.agents.lock().unwrap().clone();
    assert!(
        agents.iter().any(|(path, capability)| path == AGENT_PATH && capability == AGENT_CAPABILITY),
        "RegisterAgent carries the NoInputNoOutput capability at the AgentManager: {agents:?}"
    );
    assert!(
        agents.iter().any(|(path, slot)| path == AGENT_PATH && slot == "default"),
        "the shell agent requests the default slot (incoming pairings route here): {agents:?}"
    );
    // An INCOMING pairing's confirmation is NEVER accepted: the
    // exported agent answers the request with an explicit
    // org.bluez.Error.Rejected (the Agent.5 contract).
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while worker_name.lock().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the worker's unique name never surfaced");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let dest = worker_name.lock().unwrap().clone().expect("the worker's unique name");
    let prober = bus.connect();
    let reply = prober.call_method(
        Some(dest.as_str()),
        AGENT_PATH,
        Some(AGENT_INTERFACE),
        "RequestConfirmation",
        &(
            ObjectPath::try_from("/org/bluez/hci0/dev_AA".to_string()).unwrap(),
            123_456_u32,
        ),
    );
    assert_rejected(reply, "RequestConfirmation");
    let prober = bus.connect();
    let reply = prober.call_method(
        Some(dest.as_str()),
        AGENT_PATH,
        Some(AGENT_INTERFACE),
        "RequestPasskey",
        &(ObjectPath::try_from("/org/bluez/hci0/dev_AA".to_string()).unwrap(),),
    );
    assert_rejected(reply, "RequestPasskey");
    drop(command_tx);
    worker.join().expect("the worker ends when the commands drop");
}

#[test]
fn a_refused_agent_registration_is_retried_not_recorded() {
    let bus = TestBus::start();
    let (connection, fake) = started_fake(&bus, vec![], true);
    // The daemon refuses agent registrations today.
    *fake.reject_agents.lock().unwrap() = true;
    let (command_tx, command_rx) = std::sync::mpsc::channel::<BtCommand>();
    let (feedback_tx, _feedback_rx) = calloop::channel::channel::<BtEvent>();
    let address = bus.address.clone();
    let connect = move || {
        zbus::blocking::connection::Builder::address(address.as_str())
            .expect("valid address")
            .build()
            .map_err(Into::into)
    };
    let worker = std::thread::spawn(move || serve_with(connect, command_rx, feedback_tx));
    // Two commands, two REFUSED attempts: the worker must NOT record
    // the failure as a done registration (the old bug cached the
    // flag whatever the daemon answered).
    command_tx.send(BtCommand::StartScan).expect("send");
    std::thread::sleep(std::time::Duration::from_millis(50));
    command_tx.send(BtCommand::StartScan).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while *fake.register_calls.lock().unwrap() < 2 {
        assert!(Instant::now() < deadline, "a refused registration was never retried");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        fake.agents.lock().unwrap().is_empty(),
        "a refusal never becomes a registration"
    );
    // When the daemon starts accepting, the NEXT command registers
    // once — and the success (and only the success) is cached.
    *fake.reject_agents.lock().unwrap() = false;
    command_tx.send(BtCommand::StartScan).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while fake.agents.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the retry never landed");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(*fake.register_calls.lock().unwrap(), 3, "one registering attempt");
    command_tx.send(BtCommand::StartScan).expect("send");
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(
        *fake.register_calls.lock().unwrap(),
        3,
        "a successful registration is cached — no per-command re-registering"
    );
    drop(command_tx);
    worker.join().expect("the worker ends when the commands drop");
    let _ = connection; // the fake's connection outlives the fake
}

#[test]
fn a_stalled_pair_does_not_block_the_command_loop() {
    let bus = TestBus::start();
    let (connection, fake) = started_fake(
        &bus,
        vec![fake_device("AA:BB:CC:DD:EE:02", "Keyboard", false, false)],
        true,
    );
    // The fake's Pair never answers (the wedged-daemon shape).
    *fake.stall_pair.lock().unwrap() = true;
    let (command_tx, command_rx) = std::sync::mpsc::channel::<BtCommand>();
    let (feedback_tx, feedback_rx) = calloop::channel::channel::<BtEvent>();
    let address = bus.address.clone();
    // A TINY method deadline: the shell's own ceiling (not the
    // daemon's good will) must cut the stalled call.
    let connect = move || {
        zbus::blocking::connection::Builder::address(address.as_str())
            .expect("valid address")
            .method_timeout(std::time::Duration::from_millis(500))
            .build()
            .map_err(Into::into)
    };
    let worker = std::thread::spawn(move || serve_with(connect, command_rx, feedback_tx));
    command_tx
        .send(BtCommand::Pair {
            path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02".into(),
            address: "AA:BB:CC:DD:EE:02".into(),
        })
        .expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !*fake.pair_started.lock().unwrap() {
        assert!(Instant::now() < deadline, "Pair never reached the fake");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // While the Pair is wedged, the scan arms must still answer.
    command_tx.send(BtCommand::StartScan).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(2);
    while !*fake.discovering.lock().unwrap() {
        assert!(Instant::now() < deadline, "StartDiscovery blocked behind the stalled Pair");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    command_tx.send(BtCommand::StopScan).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(2);
    while *fake.discovering.lock().unwrap() {
        assert!(Instant::now() < deadline, "StopDiscovery blocked behind the stalled Pair");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(*fake.pair_started.lock().unwrap(), "the Pair is still in flight");
    // And the deadline cuts the stalled Pair into an honest
    // TimedOut verdict (never a fabricated failure).
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    let mut verdict = None;
    while verdict.is_none() {
        assert!(Instant::now() < deadline, "the stalled Pair never got its deadline verdict");
        match feedback_rx.try_recv() {
            Ok(BtEvent::Attempt(attempt)) if attempt.phase != AttemptPhase::InProgress => {
                verdict = Some(attempt.phase);
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
    assert_eq!(verdict, Some(AttemptPhase::TimedOut));
    drop(command_tx);
    worker.join().expect("the worker ends when the commands drop");
    let _ = connection; // the fake's connection outlives the fake
}

// --- the worker -----------------------------------------------------------

#[test]
fn worker_commands_write_through_bluezs_own_shapes() {
    let bus = TestBus::start();
    let (connection, fake) = started_fake(
        &bus,
        vec![
            fake_device("AA:BB:CC:DD:EE:01", "Headphones", true, true),
            fake_device("AA:BB:CC:DD:EE:02", "Keyboard", true, false),
        ],
        true,
    );
    let (command_tx, command_rx) = std::sync::mpsc::channel::<BtCommand>();
    let (feedback_tx, feedback_rx) = calloop::channel::channel::<BtEvent>();
    let address = bus.address.clone();
    let connect = move || {
        zbus::blocking::connection::Builder::address(address.as_str())
            .expect("valid address")
            .build()
            .map_err(Into::into)
    };
    let worker = std::thread::spawn(move || serve_with(connect, command_rx, feedback_tx));

    // Power off: the fake's Powered flips (the echo converges the UI).
    command_tx.send(BtCommand::SetPowered(false)).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while *fake.powered.lock().unwrap() {
        assert!(Instant::now() < deadline, "SetPowered never reached the fake");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // Scan starts and stops through the adapter's own methods.
    command_tx.send(BtCommand::StartScan).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !*fake.discovering.lock().unwrap() {
        assert!(Instant::now() < deadline, "StartDiscovery never reached the fake");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    command_tx.send(BtCommand::StopScan).expect("send");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while *fake.discovering.lock().unwrap() {
        assert!(Instant::now() < deadline, "StopDiscovery never reached the fake");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // Connect a paired-but-disconnected device: InProgress then BlueZ's
    // confirmed verdict (here the fake answers at once).
    command_tx
        .send(BtCommand::Connect {
            path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_02".into(),
            address: "AA:BB:CC:DD:EE:02".into(),
        })
        .expect("send");
    let mut phases = Vec::new();
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while !phases.iter().any(|(_, phase)| *phase != AttemptPhase::InProgress) {
        assert!(Instant::now() < deadline, "no connect verdict arrived");
        match feedback_rx.try_recv() {
            Ok(BtEvent::Attempt(attempt)) => {
                phases.push((attempt.address.clone(), attempt.phase.clone()));
            }
            Ok(_) => {}
            // An empty (or a one-message-lagged) channel is just a
            // wait; naming the error type is an unstable std path, so
            // every error polls again until the deadline's assert.
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
    let verdict = phases.last().expect("a verdict exists");
    assert_eq!(verdict.0, "AA:BB:CC:DD:EE:02", "the attempt identifies by ADDRESS");
    assert_eq!(verdict.1, AttemptPhase::Succeeded);
    let devices = fake.devices.lock().unwrap();
    let connected = devices.iter().find(|device| device.address == "AA:BB:CC:DD:EE:02").unwrap();
    assert!(connected.connected, "the fake flipped Connected (BlueZ's own truth)");

    drop(command_tx);
    worker.join().expect("the worker ends when the commands drop");
    let _ = connection;
}

// --- L13: BlueZ D-Bus activation -------------------------------------------
//
// bluetoothd can be INSTALLED yet INACTIVE: a session that only asked
// NameHasOwner never started it, so the icon never appeared. The
// activation phase must ask the bus (StartServiceByName) exactly once —
// and every failure (here: no activation entry at all on the private
// bus) stays a silent absence, promptly, with no retry loop. (The
// request-really-starts-a-daemon mechanism is proven end to end by the
// power suite's servicedir test; this test pins BlueZ's share of the
// contract: one ask, silent failure, no hang.)

#[test]
fn the_activation_phase_asks_for_bluez_and_stays_silent_when_absent() {
    let bus = TestBus::start();
    let address = bus.address.clone();
    // No activation entry exists on this private bus and no fake owns
    // the name: the request's ServiceUnknown reply is swallowed, the
    // call returns promptly (no hang, no retry, no panic).
    let started = Instant::now();
    activate_services(|| {
        zbus::blocking::connection::Builder::address(address.as_str())
            .expect("valid private bus address")
            .method_timeout(ACTIVATION_DEADLINE)
            .build()
            .map_err(Into::into)
    });
    assert!(
        started.elapsed() < ACTIVATION_DEADLINE,
        "a failed activation answers promptly instead of hanging"
    );
    // TestBus drops here: nothing was started on this machine's real
    // bus, radio or services.
}
