//! F18 T1 power-watcher tests. Everything runs against a PRIVATE
//! dbus-daemon started per test (the tray suite's rule): fake UPower and
//! fake power-profiles-daemon peers stand in for the real system
//! services, so a test run never reads or changes this machine's real
//! power state.

use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::connection::Builder as BlockingBuilder;
use zbus::blocking::fdo::MonitoringProxy;
use zbus::zvariant::{ObjectPath, Value};

/// An activator that never talks to a bus: most tests here are about
/// snapshots and signals, not about the activation phase (L13), and
/// `activate_services` swallows the connect failure silently — exactly
/// the honest-absence behaviour.
fn no_activation() -> Result<Connection> {
    Err(anyhow::anyhow!("this test does not exercise activation"))
}

// ---- L13: D-Bus activation ------------------------------------------------
//
// The laptop's daemons were INSTALLED but INACTIVE: the session only ever
// asked NameHasOwner, so a D-Bus-activatable service was never started and
// the battery/profile icons never appeared. One session must ask the bus
// (StartServiceByName) for each watched service, ONCE, before the first
// snapshot — and every failure stays a silent absence (no icon, no retry
// loop). The fake here is REAL activation: the private bus runs with a
// servicedir whose Exec starts this same test binary as a peer daemon —
// installed (a .service file exists) but inactive (nobody claimed the
// name), the laptop's exact shape.

#[test]
fn a_session_activates_an_installed_but_inactive_daemon_once() {
    let root = std::env::temp_dir().join(format!("oh-l13-{}", std::process::id()));
    let services = root.join("services");
    std::fs::create_dir_all(&services).expect("create the servicedir");
    let count = root.join("activations");
    let exe = std::env::current_exe().expect("the test binary");
    let peer_log = root.join("peer.log");
    let out = root.join("peer.out");
    unsafe { std::env::set_var("OSH_L13_PEER_LOG", &peer_log) };
    let bus = TestBus::start_with_servicedir(Some(&root));
    // The Exec line bakes in the bus address, which only exists after
    // the daemon started, so the entry is written only now. One entry
    // (UPower); the two profile names have NONE — "not installed" — so
    // their activation failures must stay silent.
    std::fs::write(
        services.join("org.freedesktop.UPower.service"),
        format!(
            "[D-BUS Service]\nName=org.freedesktop.UPower\nExec=/usr/bin/env OSH_L13_PEER_LOG={log} OSH_L13_PEER_ADDR={addr} OSH_L13_PEER_NAME=org.freedesktop.UPower /bin/sh -c 'echo started >> {count}; exec {exe} zz_l13_activation_peer >>{out} 2>&1'\n",
            log = peer_log.display(),
            addr = bus.address,
            count = count.display(),
            exe = exe.display(),
            out = out.display(),
        ),
    )
    .expect("write the activation entry");

    let signals = bus.connect();
    let reads = bus.connect();
    let (tx, rx) = calloop::channel::channel::<PowerEvent>();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let address = bus.address.clone();
    let handle = thread::spawn(move || {
        observe_connection_with_activation(
            &signals,
            &reads,
            &tx,
            &thread_stop,
            || {
                BlockingBuilder::address(address.as_str())
                    .expect("valid private bus address")
                    .method_timeout(Duration::from_secs(5))
                    .build()
                    .map_err(Into::into)
            },
        )
    });

    // A bounded drain of the calloop channel (its own recv has no
    // timeout).
    let wait = |rx: &calloop::channel::Channel<PowerEvent>,
                timeout: Duration|
     -> Result<PowerEvent, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match rx.try_recv() {
                Ok(event) => return Ok(event),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(TryRecvError::Empty) => {
                    return Err("no power event within the deadline".to_string())
                }
                Err(err) => return Err(format!("{err}")),
            }
        }
    };

    // THE fix: the activation request really STARTED the installed-but-
    // inactive daemon, and the first snapshot sees its battery — the
    // icon appears on the laptop (S2). The profiles stayed absent
    // (their names have no activation entry): an honest None, silently.
    let battery = wait(&rx, Duration::from_secs(15)).expect("the battery snapshot arrives");
    let profiles = wait(&rx, Duration::from_secs(10)).expect("the profiles snapshot arrives");
    assert_eq!(
        battery,
        PowerEvent::Battery(Some(BatteryState {
            percentage: 56.4,
            charging: ChargeState::Charging,
        })),
        "the activated daemon's battery is shown (the L13 bug: it never appeared)"
    );
    assert_eq!(profiles, PowerEvent::Profiles(None), "absent profiles stay absent");

    // No retry loop: the Exec ran exactly once for this session.
    thread::sleep(Duration::from_millis(300));
    let runs = std::fs::read_to_string(&count).expect("the activation counter").lines().count();
    assert_eq!(runs, 1, "the daemon was activated exactly once this session");

    // The session still ends cleanly when the shell goes away: set the
    // stop flag and unblock the session's read with any forwarded
    // message (a fresh connection's Hello makes the bus emit
    // NameOwnerChanged, which the session's rule forwards).
    stop.store(true, Ordering::Relaxed);
    let _wake = bus.connect();
    let end = handle
        .join()
        .expect("the session thread did not panic on failed activations");
    assert_eq!(end.expect("a clean end"), End::Closed);
}

/// The activation peer: NOT a behaviour test but a tiny daemon the
/// private bus can D-Bus-activate (the servicedir's Exec re-invokes
/// this same test binary with a filter matching only this function).
/// It claims the requested well-known name and serves a present
/// battery until the bus goes away. Without the peer's env (e.g. in
/// the normal suite run) it is a no-op.
#[test]
fn zz_l13_activation_peer() {
    let (Ok(address), Ok(name)) = (
        std::env::var("OSH_L13_PEER_ADDR"),
        std::env::var("OSH_L13_PEER_NAME"),
    ) else {
        return; // running as part of the normal suite: nothing to do
    };
    let log = |text: &str| {
        if let Ok(path) = std::env::var("OSH_L13_PEER_LOG") {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(file, "{text}");
            }
        }
    };
    let Ok(connection) = BlockingBuilder::address(address.as_str())
        .and_then(|builder| builder.build())
    else {
        log("connect failed");
        return; // the bus went away before we could even connect
    };
    log("connected");
    connection
        .object_server()
        .at(UPOWER_PATH, FakeUpowerRoot)
        .expect("serve the fake UPower root");
    connection
        .object_server()
        .at(
            DEVICE_DISPLAY_PATH,
            FakeDevice {
                present: Arc::new(Mutex::new(true)),
                kind: Arc::new(Mutex::new(DEVICE_TYPE_BATTERY)),
                percentage: Arc::new(Mutex::new(56.4)),
                state: Arc::new(Mutex::new(1)),
            },
        )
        .expect("serve the fake DisplayDevice");
    let name: zbus::names::WellKnownName<'static> =
        name.try_into().expect("a well-known name");
    connection
        .request_name(name)
        .inspect(|_| log("claimed"))
        .expect("claim the activated name");
    log("serving");
    // Hold the name until the private bus (or the harness timeout)
    // takes us down.
    thread::sleep(Duration::from_secs(20));
}

// ---- pure mapping --------------------------------------------------------

#[test]
fn upower_state_maps_to_the_four_charge_states() {
    assert_eq!(charge_state(1), ChargeState::Charging);
    assert_eq!(charge_state(5), ChargeState::Charging, "pending charge shows charging");
    assert_eq!(charge_state(2), ChargeState::Discharging);
    assert_eq!(charge_state(6), ChargeState::Discharging, "pending discharge shows discharging");
    assert_eq!(charge_state(4), ChargeState::Full);
    assert_eq!(charge_state(0), ChargeState::Unknown, "state 0 stays unknown, never guessed");
    assert_eq!(charge_state(3), ChargeState::Discharging, "empty means discharging");
    assert_eq!(charge_state(99), ChargeState::Unknown, "out-of-range stays unknown");
}

#[test]
fn only_a_present_battery_is_a_battery() {
    // Absent: no icon, whatever the other numbers claim.
    assert_eq!(display_battery(false, DEVICE_TYPE_BATTERY, 50.0, 2), None);
    // Present but not a battery type (the AC-only machine's DisplayDevice
    // reports a line-power type): no icon.
    assert_eq!(display_battery(true, 1, 50.0, 2), None);
    // The real shape: present battery with its live numbers.
    assert_eq!(
        display_battery(true, DEVICE_TYPE_BATTERY, 56.4, 1),
        Some(BatteryState { percentage: 56.4, charging: ChargeState::Charging })
    );
}

#[test]
fn the_newer_profile_service_wins_the_old_one_falls_back() {
    // Both owned (the reference machine's daemon registers both names):
    // the newer interface wins.
    assert_eq!(
        profile_service(|name| name == PROFILES_SERVICE_NEW || name == PROFILES_SERVICE_OLD),
        Some((PROFILES_SERVICE_NEW, PROFILES_PATH_NEW))
    );
    // Only the classic name (an older daemon): the fallback.
    assert_eq!(
        profile_service(|name| name == PROFILES_SERVICE_OLD),
        Some((PROFILES_SERVICE_OLD, PROFILES_PATH_OLD))
    );
    // Neither: service absent → no icon.
    assert_eq!(profile_service(|_| false), None);
}

#[test]
fn the_battery_line_carries_percentage_and_state() {
    let line = |state| battery_line(&BatteryState { percentage: 76.4, charging: state });
    assert_eq!(line(ChargeState::Charging), "Battery · 76% · charging");
    assert_eq!(line(ChargeState::Discharging), "Battery · 76% · discharging");
    assert_eq!(line(ChargeState::Full), "Battery · 76% · full");
    assert_eq!(
        line(ChargeState::Unknown),
        "Battery · 76%",
        "an unknown state is omitted, never invented"
    );
    // Rounding is display-only: half-up to a whole percent.
    assert_eq!(
        battery_line(&BatteryState { percentage: 20.5, charging: ChargeState::Discharging }),
        "Battery · 21% · discharging"
    );
}

#[test]
fn profiles_parse_reads_daemon_order_and_active() {
    fn profile_dict(name: &str) -> Value<'static> {
        let mut dict = std::collections::HashMap::new();
        dict.insert("Profile".to_string(), Value::from(name.to_string()));
        Value::from(dict)
    }
    let profiles = Value::from(vec![
        profile_dict("power-saver"),
        profile_dict("balanced"),
        profile_dict("performance"),
    ]);
    let active = Value::from("balanced");
    assert_eq!(
        parse_profiles_state(Some(&profiles), Some(&active)),
        Some(ProfilesState {
            available: vec![
                "power-saver".to_string(),
                "balanced".to_string(),
                "performance".to_string()
            ],
            active: "balanced".to_string(),
        }),
        "daemon order is kept verbatim"
    );
    // A half-answered daemon shows nothing rather than an invented list.
    assert_eq!(parse_profiles_state(None, Some(&active)), None);
    assert_eq!(parse_profiles_state(Some(&profiles), None), None);
}

#[test]
fn signals_classify_by_service_interface_and_path() {
    let display = "/org/freedesktop/UPower/devices/DisplayDevice";
    assert_eq!(
        classify_signal(Some(PROPERTIES_INTERFACE), Some("PropertiesChanged"), Some(display), display, Some(DEVICE_INTERFACE)),
        SignalKind::BatteryChange
    );
    assert_eq!(
        classify_signal(Some(PROPERTIES_INTERFACE), Some("PropertiesChanged"), Some(PROFILES_PATH_NEW), display, Some(PROFILES_SERVICE_NEW)),
        SignalKind::ProfilesChange,
        "the newer interface's echo classifies"
    );
    assert_eq!(
        classify_signal(Some(PROPERTIES_INTERFACE), Some("PropertiesChanged"), Some(PROFILES_PATH_OLD), display, Some(PROFILES_SERVICE_OLD)),
        SignalKind::ProfilesChange,
        "the classic interface's echo classifies too"
    );
    // Another UPower device's change (not the DisplayDevice) is noise.
    assert_eq!(
        classify_signal(Some(PROPERTIES_INTERFACE), Some("PropertiesChanged"), Some("/org/freedesktop/UPower/devices/mouse_BAT0"), display, Some(DEVICE_INTERFACE)),
        SignalKind::Other
    );
    assert_eq!(
        classify_signal(Some(UPOWER_INTERFACE), Some("DeviceAdded"), Some(UPOWER_PATH), display, None),
        SignalKind::UpowerMembership
    );
    assert_eq!(
        classify_signal(Some(UPOWER_INTERFACE), Some("DeviceRemoved"), Some(UPOWER_PATH), display, None),
        SignalKind::UpowerMembership
    );
    assert_eq!(
        classify_signal(Some(DBUS_INTERFACE), Some("NameOwnerChanged"), None, display, None),
        SignalKind::NameOwnerChanged
    );
    assert_eq!(classify_signal(Some("org.example"), Some("Ping"), None, display, None), SignalKind::Other);
}

// ---- private-bus integration --------------------------------------------
//
// Every test starts its own dbus-daemon and connects by address, so the
// machine's REAL system bus is never touched (the tray suite's rule).

struct TestBus {
    child: Child,
    address: String,
}

impl TestBus {
    fn start() -> Self {
        Self::start_with_servicedir(None)
    }

    /// A private daemon with an optional D-Bus servicedir: service files
    /// in it make names REALLY activatable (the bus runs their Exec on
    /// StartServiceByName) — the installed-but-inactive laptop's shape.
    fn start_with_servicedir(root: Option<&std::path::Path>) -> Self {
        let mut command = Command::new("dbus-daemon");
        if let Some(root) = root {
            let services = root.join("services");
            std::fs::create_dir_all(&services).expect("create the services dir");
            let conf = root.join("bus.conf");
            std::fs::write(
                &conf,
                format!(
                    "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN\" \
                     \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
                     <busconfig>\n\
                       <type>session</type>\n\
                       <listen>unix:tmpdir=/tmp</listen>\n\
                       <auth>EXTERNAL</auth>\n\
                       <policy context=\"default\">\n\
                         <allow send_destination=\"*\" eavesdrop=\"true\"/>\n\
                         <allow eavesdrop=\"true\"/>\n\
                         <allow own=\"*\"/>\n\
                         <allow user=\"*\"/>\n\
                       </policy>\n\
                       <servicedir>{}</servicedir>\n\
                     </busconfig>\n",
                    services.display()
                ),
            )
            .expect("write the private bus config");
            command.arg(format!("--config-file={}", conf.display()));
        } else {
            command.arg("--session");
        }
        command.args(["--nofork", "--print-address=1"]);
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start a private dbus-daemon");
        let stdout = child.stdout.take().expect("dbus-daemon address pipe");
        let mut address = String::new();
        BufReader::new(stdout)
            .read_line(&mut address)
            .expect("read the private bus address");
        Self {
            child,
            address: address.trim().to_string(),
        }
    }

    fn connect(&self) -> Connection {
        BlockingBuilder::address(self.address.as_str())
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

/// The fake DisplayDevice's battery properties. Tests mutate these
/// through `Properties.Set`, which the object server answers with the
/// real `PropertiesChanged` shape.
struct FakeDevice {
    present: Arc<Mutex<bool>>,
    kind: Arc<Mutex<u32>>,
    percentage: Arc<Mutex<f64>>,
    state: Arc<Mutex<u32>>,
}

/// A fake UPower root object: answers `GetDisplayDevice` with the
/// DisplayDevice path.
struct FakeUpowerRoot;

#[zbus::interface(name = "org.freedesktop.UPower")]
impl FakeUpowerRoot {
    fn get_display_device(&self) -> ObjectPath<'static> {
        ObjectPath::try_from(DEVICE_DISPLAY_PATH.to_string()).expect("static path")
    }
}

const DEVICE_DISPLAY_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";

#[zbus::interface(name = "org.freedesktop.UPower.Device")]
impl FakeDevice {
    #[zbus(property, name = "IsPresent")]
    fn is_present(&self) -> bool {
        *self.present.lock().unwrap()
    }

    #[zbus(property, name = "IsPresent")]
    fn set_is_present(&mut self, value: bool) {
        *self.present.lock().unwrap() = value;
    }

    #[zbus(property, name = "Type")]
    fn kind_prop(&self) -> u32 {
        *self.kind.lock().unwrap()
    }

    #[zbus(property, name = "Percentage")]
    fn percentage(&self) -> f64 {
        *self.percentage.lock().unwrap()
    }

    #[zbus(property, name = "Percentage")]
    fn set_percentage(&mut self, value: f64) {
        *self.percentage.lock().unwrap() = value;
    }

    #[zbus(property, name = "State")]
    fn state(&self) -> u32 {
        *self.state.lock().unwrap()
    }

    #[zbus(property, name = "State")]
    fn set_state(&mut self, value: u32) {
        *self.state.lock().unwrap() = value;
    }
}

/// A fake power-profiles-daemon under `interface` at `path`: the two
/// properties the shell reads (`Profiles`, `ActiveProfile`) plus the
/// write the shell performs (`Properties.Set` → `ActiveProfile`).
struct FakeProfiles {
    active: Arc<Mutex<String>>,
    sets: Arc<Mutex<Vec<String>>>,
}

fn fake_profiles_list() -> Vec<std::collections::HashMap<String, zbus::zvariant::Value<'static>>> {
    ["power-saver", "balanced", "performance"]
        .iter()
        .map(|name| {
            let mut dict = std::collections::HashMap::new();
            dict.insert("Profile".to_string(), zbus::zvariant::Value::from(*name));
            dict
        })
        .collect()
}

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl FakeProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        self.active.lock().unwrap().clone()
    }

    #[zbus(property)]
    fn set_active_profile(&mut self, value: String) {
        self.sets.lock().unwrap().push(value.clone());
        *self.active.lock().unwrap() = value;
    }

    #[zbus(property)]
    fn profiles(&self) -> Vec<std::collections::HashMap<String, zbus::zvariant::Value<'static>>> {
        fake_profiles_list()
    }
}

/// The classic name needs its own interface impl (the interface name is
/// baked into the trait), sharing the same state.
struct FakeProfilesOld(FakeProfiles);

#[zbus::interface(name = "net.hadess.PowerProfiles")]
impl FakeProfilesOld {
    #[zbus(property)]
    fn active_profile(&self) -> String {
        self.0.active.lock().unwrap().clone()
    }

    #[zbus(property)]
    fn set_active_profile(&mut self, value: String) {
        self.0.sets.lock().unwrap().push(value.clone());
        *self.0.active.lock().unwrap() = value;
    }

    #[zbus(property)]
    fn profiles(&self) -> Vec<std::collections::HashMap<String, zbus::zvariant::Value<'static>>> {
        fake_profiles_list()
    }
}

/// One watch session against the private bus, driven on its own thread
/// (the tray suite's Session shape).
struct Session {
    events: calloop::channel::Channel<PowerEvent>,
    /// Battery events set aside while a profiles waiter was at the
    /// channel (the sources' order is not pinned across the two).
    stashed_battery: Mutex<Vec<Option<BatteryState>>>,
    /// Profiles events set aside while a battery waiter was at the
    /// channel.
    stashed_profiles: Mutex<Vec<Option<ProfilesState>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    address: String,
}

impl Session {
    fn start(bus: &TestBus) -> Self {
        let (tx, events) = calloop::channel::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let address = bus.address.clone();
        let thread_address = address.clone();
        let handle = thread::spawn(move || {
            // Retry the connect: one transient failure must not strand
            // the session as a dead, silent thread (the watcher loop's
            // own backoff, mirrored by the harness). Bounded: after the
            // harness is gone the daemon is dead and retrying forever
            // would leak a spinning thread into the rest of the suite.
            let mut failures = 0usize;
            loop {
                if thread_stop.load(Ordering::Relaxed) || failures > 100 {
                    break;
                }
                // Two connections per attempt, exactly like the watcher:
                // signals and reads never share a socket reader.
                let signals = BlockingBuilder::address(thread_address.as_str())
                    .and_then(|b| b.build());
                let reads = BlockingBuilder::address(thread_address.as_str()).and_then(|b| b.build());
                match (signals, reads) {
                    (Ok(signals), Ok(reads)) => {
                        failures = 0;
                        let _ = observe_connection_with_activation(
                            &signals,
                            &reads,
                            &tx,
                            &thread_stop,
                            no_activation,
                        );
                    }
                    _ => {
                        failures += 1;
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        Self {
            events,
            stashed_battery: Mutex::new(Vec::new()),
            stashed_profiles: Mutex::new(Vec::new()),
            stop,
            handle: Some(handle),
            address,
        }
    }

    fn next(&self) -> PowerEvent {
        // The same generous window the tray harness waits with; only a
        // genuine regression (or a dead harness thread) pays it.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.events.try_recv() {
                Ok(event) => return event,
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TryRecvError::Empty) => panic!(
                    "no power event within 10s (watcher thread finished: {})",
                    self.handle.as_ref().map(|h| h.is_finished()).unwrap_or(true)
                ),
                Err(TryRecvError::Disconnected) => panic!("power event channel closed"),
            }
        }
    }

    /// The next battery event, waiting as long as `next` does. Events
    /// of the other kind are queued for THEIR kind's waiter, never
    /// discarded — the two sources' event order is not pinned, and a
    /// skip-and-lose loop starves the second waiter until its deadline
    /// (this exact bug made the suite order-dependent).
    fn next_battery(&self) -> Option<BatteryState> {
        // Another waiter may already have set a battery event aside.
        if let Some(battery) = self.stashed_battery.lock().unwrap().pop() {
            return battery;
        }
        loop {
            match self.next() {
                PowerEvent::Battery(battery) => return battery,
                PowerEvent::Profiles(profiles) => {
                    self.stashed_profiles.lock().unwrap().push(profiles);
                }
            }
        }
    }

    /// The next profiles event, waiting as long as `next` does; other
    /// kinds are queued for their own waiter (see [`Self::next_battery`]).
    fn next_profiles(&self) -> Option<ProfilesState> {
        if let Some(profiles) = self.stashed_profiles.lock().unwrap().pop() {
            return profiles;
        }
        loop {
            match self.next() {
                PowerEvent::Profiles(profiles) => return profiles,
                PowerEvent::Battery(battery) => {
                    self.stashed_battery.lock().unwrap().push(battery);
                }
            }
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The watcher sits in a blocking signal read behind NARROW match
        // rules, so the wakeup must be a signal one of those rules
        // delivers: a battery-shaped PropertiesChanged on the display
        // path (harmless for the watcher to process).
        if let Ok(connection) = BlockingBuilder::address(self.address.as_str())
            .and_then(|builder| builder.build())
        {
            let _ = connection.emit_signal(
                None::<&str>,
                DEVICE_DISPLAY_PATH,
                PROPERTIES_INTERFACE,
                "PropertiesChanged",
                &(
                    DEVICE_INTERFACE.to_string(),
                    std::collections::HashMap::<String, Value<'static>>::new(),
                    Vec::<String>::new(),
                ),
            );
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Sets one property through the standard interface (what an outside
/// tool would do), letting the object server emit the real
/// `PropertiesChanged` shape. `destination` is the fake daemon's
/// well-known name — a method call without one routes nowhere.
#[allow(clippy::too_many_arguments)]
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

/// Starts the fake UPower and returns its CONNECTION (dropping a zbus
/// connection ends its served objects, so the caller must keep it
/// alive) plus the mutable battery handles.
#[allow(clippy::type_complexity)]
fn start_fake_upower(bus: &TestBus) -> (Connection, FakeDeviceHandle) {
    let present = Arc::new(Mutex::new(true));
    let kind = Arc::new(Mutex::new(DEVICE_TYPE_BATTERY));
    let percentage = Arc::new(Mutex::new(56.4));
    let state = Arc::new(Mutex::new(1));
    let connection = bus.connect();
    connection
        .object_server()
        .at(
            UPOWER_PATH,
            FakeUpowerRoot,
        )
        .expect("serve the fake UPower root");
    let device = FakeDevice {
        present: present.clone(),
        kind: kind.clone(),
        percentage: percentage.clone(),
        state: state.clone(),
    };
    connection
        .object_server()
        .at(DEVICE_DISPLAY_PATH, device)
        .expect("serve the fake DisplayDevice");
    let _ = connection.request_name(UPOWER_SERVICE);
    // The first snapshot must see the name: wait until the daemon
    // answers has_owner (the Reply alone is not the observable).
    let dbus = zbus::blocking::fdo::DBusProxy::new(&connection).expect("bus proxy");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !dbus
        .name_has_owner(UPOWER_SERVICE.try_into().expect("well-known name"))
        .unwrap_or(false)
    {
        assert!(Instant::now() < deadline, "the fake UPower name never became visible");
        thread::sleep(Duration::from_millis(5));
    }
    (
        connection,
        FakeDeviceHandle {
            present,
            kind,
            percentage,
            state,
        },
    )
}

// The fields ride the fake's runtime-dispatched property getters (the
// object server calls them through GetAll; the compiler cannot see it).
#[allow(dead_code)]
struct FakeDeviceHandle {
    present: Arc<Mutex<bool>>,
    kind: Arc<Mutex<u32>>,
    percentage: Arc<Mutex<f64>>,
    state: Arc<Mutex<u32>>,
}

fn start_fake_profiles_new(
    bus: &TestBus,
) -> (Connection, Arc<Mutex<String>>, Arc<Mutex<Vec<String>>>) {
    let active = Arc::new(Mutex::new("balanced".to_string()));
    let sets = Arc::new(Mutex::new(Vec::new()));
    let connection = bus.connect();
    connection
        .object_server()
        .at(
            PROFILES_PATH_NEW,
            FakeProfiles {
                active: active.clone(),
                sets: sets.clone(),
            },
        )
        .expect("serve the fake profile daemon");
    let _ = connection.request_name(PROFILES_SERVICE_NEW);
    let dbus = zbus::blocking::fdo::DBusProxy::new(&connection).expect("bus proxy");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !dbus
        .name_has_owner(PROFILES_SERVICE_NEW.try_into().expect("well-known name"))
        .unwrap_or(false)
    {
        assert!(Instant::now() < deadline, "the fake profile name never became visible");
        thread::sleep(Duration::from_millis(5));
    }
    (connection, active, sets)
}

#[test]
fn the_signal_rules_are_narrow() {
    // Finding: a broad all-signals rule feeds every signal on the bus
    // into a bounded queue and deserializes unrelated payloads. The
    // watcher subscribes with one narrow rule per watched subject
    // instead; nothing else is ever delivered.
    let rules = signal_rules().expect("the rules build");
    let texts: Vec<String> = rules.iter().map(|rule| rule.to_string()).collect();
    // Battery: the display device's property changes, nothing else.
    assert!(
        texts.iter().any(|t| t.contains("interface='org.freedesktop.DBus.Properties'")
            && t.contains("member='PropertiesChanged'")
            && t.contains("arg0='org.freedesktop.UPower.Device'")),
        "a narrow battery rule exists, got {texts:?}"
    );
    // Profiles: each service name's property changes, pinned to its own
    // object path.
    assert!(
        texts.iter().any(|t| t.contains("arg0='org.freedesktop.UPower.PowerProfiles'")
            && t.contains("/org/freedesktop/UPower/PowerProfiles")),
        "a narrow new-name rule exists, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("arg0='net.hadess.PowerProfiles'")
            && t.contains("/net/hadess/PowerProfiles")),
        "a narrow classic-name rule exists, got {texts:?}"
    );
    // UPower membership (DeviceAdded/DeviceRemoved on UPower's own
    // interface) and the bus's NameOwnerChanged.
    assert!(
        texts.iter().any(|t| t.contains("interface='org.freedesktop.UPower'")),
        "an upower-membership rule exists, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("sender='org.freedesktop.DBus'")
            && t.contains("member='NameOwnerChanged'")),
        "a name-ownership rule exists, got {texts:?}"
    );
    // Nothing catches unrelated noise: no rule matches a bare
    // PropertiesChanged without its arg0 subject.
    for text in &texts {
        if text.contains("member='PropertiesChanged'") {
            assert!(
                text.contains("arg0='"),
                "every PropertiesChanged rule pins arg0, got {text}"
            );
        }
    }
}

#[test]
fn unrelated_property_changes_never_reach_the_watcher() {
    // End to end: unrelated signals on the bus produce no events (the
    // daemon-side arg filter keeps them out of the queues entirely),
    // while a real battery change still arrives.
    let bus = TestBus::start();
    let (_upower, battery) = start_fake_upower(&bus);
    let (_profiles_conn, _active, _sets) = start_fake_profiles_new(&bus);
    let mut session = Session::start(&bus);
    assert!(session.next_battery().is_some());
    assert!(session.next_profiles().is_some());

    // Unrelated noise: another interface's PropertiesChanged and a
    // wholly foreign signal.
    let noisemaker = bus.connect();
    noisemaker
        .emit_signal(
            None::<&str>,
            "/org/example/Object",
            PROPERTIES_INTERFACE,
            "PropertiesChanged",
            &(
                "org.example.Unrelated".to_string(),
                std::collections::HashMap::<String, Value<'static>>::new(),
                Vec::<String>::new(),
            ),
        )
        .expect("emit the unrelated change");
    noisemaker
        .emit_signal(None::<&str>, "/org/example/Object", "org.example.Noise", "Ping", &())
        .expect("emit the foreign signal");

    // A bounded quiet window proves nothing was queued.
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        match session.events.try_recv() {
            Ok(event) => panic!("unrelated noise produced {event:?}"),
            Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => panic!("the event channel closed"),
        }
    }

    // The watched subject still flows.
    *battery.percentage.lock().unwrap() = 40.0;
    set_property(
        &bus.connect(),
        UPOWER_SERVICE,
        DEVICE_DISPLAY_PATH,
        DEVICE_INTERFACE,
        "Percentage",
        Value::from(40.0),
    );
    assert_eq!(
        session.next_battery(),
        Some(BatteryState { percentage: 40.0, charging: ChargeState::Charging })
    );
    session.stop();
}

#[test]
fn the_watcher_reconnects_and_invalidates_when_the_stream_ends() {
    // Finding: iterator exhaustion (or any session error) used to end
    // the watcher thread with stale state on the pill. The watcher must
    // instead send None (invalidate) and reconnect with the backoff.
    let bus1 = TestBus::start();
    let (_upower1, _battery1) = start_fake_upower(&bus1);
    let (_profiles1, _active1, _sets1) = start_fake_profiles_new(&bus1);
    let bus2 = TestBus::start();
    let (_upower2, _battery2) = start_fake_upower(&bus2);
    let (_profiles2, _active2, _sets2) = start_fake_profiles_new(&bus2);

    let (tx, rx) = calloop::channel::channel::<PowerEvent>();
    let first_addresses = Mutex::new(vec![bus1.address.clone(), bus1.address.clone()]);
    let bus2_address = bus2.address.clone();
    let connect = move || -> Result<Connection> {
        let address = match first_addresses.lock().unwrap().pop() {
            Some(address) => address,
            None => bus2_address.clone(),
        };
        BlockingBuilder::address(address.as_str())
            .and_then(|b| b.build())
            .map_err(Into::into)
    };
    let handle = thread::spawn(move || {
        let _ = watch_connecting(connect, tx);
    });
    // A bounded drain of the calloop channel (its own recv has no
    // timeout).
    let wait = |rx: &calloop::channel::Channel<PowerEvent>,
                timeout: Duration|
     -> Result<PowerEvent, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match rx.try_recv() {
                Ok(event) => return Ok(event),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(TryRecvError::Empty) => {
                    return Err("no power event within the deadline".to_string())
                }
                Err(TryRecvError::Disconnected) => {
                    return Err("the power event channel closed".to_string())
                }
            }
        }
    };
    let ten = Duration::from_secs(10);

    // Session 1 on bus1: the snapshots.
    assert!(
        matches!(wait(&rx, ten), Ok(PowerEvent::Battery(Some(_)))),
        "session 1 battery snapshot"
    );
    assert!(
        matches!(wait(&rx, ten), Ok(PowerEvent::Profiles(Some(_)))),
        "session 1 profiles snapshot"
    );

    // bus1 dies: the stream ends, the shown state is invalidated BEFORE
    // the reconnect (never stale icons), then session 2 resumes on bus2.
    drop(bus1);
    assert_eq!(
        wait(&rx, ten),
        Ok(PowerEvent::Battery(None)),
        "battery invalidated"
    );
    assert_eq!(
        wait(&rx, ten),
        Ok(PowerEvent::Profiles(None)),
        "profiles invalidated"
    );
    assert!(
        matches!(wait(&rx, ten), Ok(PowerEvent::Battery(Some(_)))),
        "session 2 battery snapshot"
    );
    assert!(
        matches!(wait(&rx, ten), Ok(PowerEvent::Profiles(Some(_)))),
        "session 2 profiles snapshot"
    );

    // End the watcher: drop the receiver and wake the session with a
    // battery-shaped signal (the watcher sits in a blocking read; the
    // next send observes the drop and ends the thread).
    drop(rx);
    let connection = bus2.connect();
    let _ = connection.emit_signal(
        None::<&str>,
        DEVICE_DISPLAY_PATH,
        PROPERTIES_INTERFACE,
        "PropertiesChanged",
        &(
            DEVICE_INTERFACE.to_string(),
            std::collections::HashMap::<String, Value<'static>>::new(),
            Vec::<String>::new(),
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(handle.is_finished(), "the watcher ends when the receiver drops");
}

#[test]
fn observe_ends_instead_of_hanging_when_the_bus_dies() {
    let bus = TestBus::start();
    let signals = bus.connect();
    let reads = bus.connect();
    let (tx, events) = calloop::channel::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = thread::spawn(move || {
        observe_connection_with_activation(&signals, &reads, &tx, &stop, no_activation)
    });
    // Let it subscribe and snapshot, then kill the daemon: the session
    // must END (StreamEnded or an error — reconnect-worthy), never hang
    // and never claim Closed.
    thread::sleep(Duration::from_millis(200));
    drop(bus);
    let deadline = Instant::now() + Duration::from_secs(10);
    let outcome = loop {
        if Instant::now() >= deadline {
            panic!("observe_connection hung on a dead bus");
        }
        if handle.is_finished() {
            break handle.join().expect("the observe thread joins");
        }
        thread::sleep(Duration::from_millis(10));
    };
    drop(events);
    match outcome {
        Ok(End::StreamEnded) => {}
        Err(_) => {}
        Ok(End::Closed) => panic!("a dead bus is a stream end, not a closed receiver"),
    }
}

#[test]
fn per_kind_waiters_never_lose_the_other_kinds_event() {
    // The sources' event order is not pinned: a profiles event may
    // arrive between two battery events (and vice versa). A battery
    // waiter must park the profiles event for ITS OWN waiter, and the
    // profiles waiter must find it there — the old pop-and-continue
    // discarded it and the profiles waiter starved to its deadline.
    let (tx, rx) = calloop::channel::channel();
    tx.send(PowerEvent::Profiles(None)).expect("send profiles");
    tx.send(PowerEvent::Battery(None)).expect("send battery");
    let session = Session {
        events: rx,
        stashed_battery: Mutex::new(Vec::new()),
        stashed_profiles: Mutex::new(Vec::new()),
        stop: Arc::new(AtomicBool::new(false)),
        handle: None,
        address: String::new(),
    };
    // The battery waiter returns the battery event, parking the
    // profiles event that came in first — in the PROFILES queue.
    assert_eq!(session.next_battery(), None);
    assert_eq!(
        session.stashed_profiles.lock().unwrap().len(),
        1,
        "the skipped profiles event is queued for its own waiter"
    );
    assert!(session.stashed_battery.lock().unwrap().is_empty());
    // The profiles waiter reads the parked event back instantly (the
    // old loop blocked here until the deadline, having dropped it).
    assert_eq!(session.next_profiles(), None);
    // And the queues settle empty: no event was invented either.
    assert!(session.stashed_battery.lock().unwrap().is_empty());
    assert!(session.stashed_profiles.lock().unwrap().is_empty());
}

#[test]
fn battery_and_profiles_snapshot_on_start_and_follow_changes() {
    let bus = TestBus::start();
    let (_upower, battery) = start_fake_upower(&bus);
    let (_profiles_conn, active, _sets) = start_fake_profiles_new(&bus);
    let mut session = Session::start(&bus);

    // Startup snapshots: the fake battery (56.4% charging) and the fake
    // profile list with `balanced` active.
    assert_eq!(
        session.next_battery(),
        Some(BatteryState { percentage: 56.4, charging: ChargeState::Charging })
    );
    assert_eq!(
        session.next_profiles(),
        Some(ProfilesState {
            available: vec![
                "power-saver".to_string(),
                "balanced".to_string(),
                "performance".to_string()
            ],
            active: "balanced".to_string(),
        })
    );

    // An external battery change arrives as PropertiesChanged (the same
    // shape upowerd emits) and re-snapshots the state.
    *battery.percentage.lock().unwrap() = 40.0;
    *battery.state.lock().unwrap() = 2;
    set_property(
        &bus.connect(),
        UPOWER_SERVICE,
        DEVICE_DISPLAY_PATH,
        DEVICE_INTERFACE,
        "Percentage",
        Value::from(40.0),
    );
    assert_eq!(
        session.next_battery(),
        Some(BatteryState { percentage: 40.0, charging: ChargeState::Discharging }),
        "the external change is reflected (S2)"
    );

    // An external profile switch: the daemon's echo carries the new
    // active profile (S3).
    *active.lock().unwrap() = "performance".to_string();
    set_property(
        &bus.connect(),
        PROFILES_SERVICE_NEW,
        PROFILES_PATH_NEW,
        PROFILES_SERVICE_NEW,
        "ActiveProfile",
        Value::from("performance"),
    );
    let profiles = session.next_profiles().expect("profiles follow the echo");
    assert_eq!(profiles.active, "performance");

    session.stop();
}

#[test]
fn a_vanished_service_reports_none_and_a_new_one_reports_state() {
    let bus = TestBus::start();
    let (upower, battery) = start_fake_upower(&bus);
    let (profiles, active, _sets) = start_fake_profiles_new(&bus);
    let mut session = Session::start(&bus);
    assert!(session.next_battery().is_some());
    assert!(session.next_profiles().is_some());

    // The daemons die (the laptop's upowerd restarting): both sources
    // report nothing to show — never stale invented state. The names
    // are released EXPLICITLY: a Connection's implicit close on drop
    // happens asynchronously inside zbus, so the NameOwnerChanged the
    // watcher follows would race these assertions; a release is
    // synchronous and exercises the same watcher path a real daemon
    // restart takes. The drops are cleanup only.
    release_name(&upower, UPOWER_SERVICE);
    release_name(&profiles, PROFILES_SERVICE_NEW);
    drop(battery);
    drop(active);
    assert_eq!(session.next_battery(), None, "a vanished UPower draws no icon");
    assert_eq!(session.next_profiles(), None, "a vanished profile daemon draws no icon");

    session.stop();
}

/// Releases a well-known name synchronously (the bus answers before
/// the NameOwnerChanged fans out).
fn release_name(connection: &Connection, name: &str) {
    let dbus = zbus::blocking::fdo::DBusProxy::new(connection).expect("bus proxy");
    dbus.release_name(name.try_into().expect("well-known name"))
        .expect("release the fake's name");
}

#[test]
fn a_machine_without_battery_or_service_reports_none() {
    let bus = TestBus::start();
    let mut session = Session::start(&bus);
    assert_eq!(session.next_battery(), None, "no UPower → no battery icon");
    assert_eq!(session.next_profiles(), None, "no profile service → no icon");
    session.stop();
}

#[test]
fn the_classic_profile_service_name_is_the_fallback() {
    let bus = TestBus::start();
    let active = Arc::new(Mutex::new("balanced".to_string()));
    let sets = Arc::new(Mutex::new(Vec::new()));
    let connection = bus.connect();
    connection
        .object_server()
        .at(
            PROFILES_PATH_OLD,
            FakeProfilesOld(FakeProfiles {
                active: active.clone(),
                sets: sets.clone(),
            }),
        )
        .expect("serve the fake classic daemon");
    let _ = connection.request_name(PROFILES_SERVICE_OLD);

    let mut session = Session::start(&bus);
    let profiles = session.next_profiles().expect("the fallback daemon snapshots");
    assert_eq!(profiles.active, "balanced", "the classic name answers");
    assert_eq!(profiles.available.len(), 3);

    // A write against the fallback daemon reaches the classic name.
    let connection = bus.connect();
    let (service, _path) = set_active_profile(&connection, "power-saver").expect("the write succeeds");
    assert_eq!(service, PROFILES_SERVICE_OLD, "the write goes to the owned service");
    assert_eq!(active.lock().unwrap().as_str(), "power-saver");
    session.stop();
}

#[test]
fn set_active_profile_writes_the_daemon_and_rejects_an_absent_service() {
    let bus = TestBus::start();
    let (_connection, _active, sets) = start_fake_profiles_new(&bus);

    // A write lands on the newer service.
    let connection = bus.connect();
    let (service, _path) = set_active_profile(&connection, "power-saver").expect("the write succeeds");
    assert_eq!(service, PROFILES_SERVICE_NEW);
    assert_eq!(sets.lock().unwrap().as_slice(), ["power-saver".to_string()]);

    // No profile service on the bus: the write fails honestly.
    let empty = TestBus::start();
    let connection = empty.connect();
    assert!(
        set_active_profile(&connection, "balanced").is_err(),
        "no service → an honest error, never a fabricated success"
    );
}

#[test]
fn the_watcher_stops_when_the_receiver_drops() {
    let bus = TestBus::start();
    let (_upower, _battery) = start_fake_upower(&bus);
    let (_profiles, _active, _sets) = start_fake_profiles_new(&bus);
    let (tx, events) = calloop::channel::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let address = bus.address.clone();
    let handle = thread::spawn(move || {
        let Ok(signals) = BlockingBuilder::address(address.as_str()).and_then(|b| b.build()) else {
            return;
        };
        let Ok(reads) = BlockingBuilder::address(address.as_str()).and_then(|b| b.build()) else {
            return;
        };
        let _ = observe_connection_with_activation(&signals, &reads, &tx, &thread_stop, no_activation);
    });
    // Let it snapshot, then drop the receiver: the watcher must end at
    // its next send. A real battery signal unblocks the read so the
    // send (and the drop) is actually observed.
    thread::sleep(Duration::from_millis(200));
    drop(events);
    let connection = bus.connect();
    let _ = connection.emit_signal(
        None::<&str>,
        DEVICE_DISPLAY_PATH,
        PROPERTIES_INTERFACE,
        "PropertiesChanged",
        &(
            DEVICE_INTERFACE.to_string(),
            std::collections::HashMap::<String, Value<'static>>::new(),
            Vec::<String>::new(),
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.is_finished() == false && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(handle.is_finished(), "the watcher ends when the receiver drops");
}
