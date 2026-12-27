//! Isolated mock Wayland server speaking the raw wire protocol on a
//! private socket under the temp dir: registry -> `wl_output` + gamma
//! manager globals -> per-output controls -> `gamma_size` events ->
//! `set_gamma` descriptors. The REAL client stack runs against it
//! (`Connection::from_socket` + sctk registry/output state + the rig), so
//! acquisition -> event -> set_gamma is proven on the wire, with no live
//! session and no real compositor anywhere.

use super::*;
use std::io::{Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread;

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};

use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::protocol::wl_output;

// ---- wire helpers (little-endian, size<<16|opcode headers) ----

fn event(obj: u32, opcode: u16, args: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(8 + args.len());
    m.extend_from_slice(&obj.to_le_bytes());
    let size = (8 + args.len()) as u32;
    m.extend_from_slice(&((size << 16) | opcode as u32).to_le_bytes());
    m.extend_from_slice(args);
    m
}

fn str_arg(s: &str) -> Vec<u8> {
    let mut b = ((s.len() as u32) + 1).to_le_bytes().to_vec();
    b.extend_from_slice(s.as_bytes());
    b.push(0);
    while b.len() % 4 != 0 {
        b.push(0);
    }
    b
}

fn u32_arg(v: u32) -> Vec<u8> {
    v.to_le_bytes().to_vec()
}

/// The `global` event body for one wl_output advertisement.
fn advertise_output(name: u32) -> Vec<u8> {
    let mut args = u32_arg(name);
    args.extend(str_arg("wl_output"));
    args.extend(u32_arg(1));
    args
}

fn i32_arg(v: i32) -> Vec<u8> {
    v.to_le_bytes().to_vec()
}

fn read_u32(buf: &[u8], pos: &mut usize) -> u32 {
    let v = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    v
}

fn read_str(buf: &[u8], pos: &mut usize) -> String {
    let len = read_u32(buf, pos) as usize;
    let s = String::from_utf8_lossy(&buf[*pos..*pos + len - 1]).into_owned();
    *pos += len;
    *pos = (*pos + 3) & !3; // arguments pad to 4 bytes
    s
}

/// Everything the mock observed on the wire.
#[derive(Clone, Default)]
struct MockLog {
    registry: Option<u32>,      // the client's wl_registry id
    outputs: Vec<u32>,          // bound wl_output ids, in order
    managers: Vec<u32>,         // bound gamma manager ids (one per acquisition)
    controls: Vec<u32>,         // created gamma control ids, in order
    ramps: Vec<(u32, Vec<u8>)>, // set_gamma: (control id, raw LUT bytes)
    destroys: Vec<u32>,         // every destroy request's object id, in order
    wire: Vec<(char, u32)>,     // ordered control creates ('C') and destroys ('D')
}

type SharedLog = Arc<Mutex<MockLog>>;

enum Cmd {
    /// Deliver gamma_size for the second control (late sizing).
    SizeSecond(u32),
    /// Deliver `failed` for the first control (compositor refusal).
    FailFirst,
    /// Deliver `failed` for the second control too (all outputs lost).
    FailSecond,
    /// Deliver gamma_size for the newest control (reconciliation retry).
    SizeLast(u32),
    /// Advertise a brand-new wl_output global (hotplug simulation).
    AddOutput,
}

fn handle_message(
    stream: &mut UnixStream,
    shared: &SharedLog,
    fds: &mut VecDeque<OwnedFd>,
    pending_dones: &mut Vec<u32>,
    obj: u32,
    opcode: u16,
    body: &[u8],
) {
    // wl_display (id 1): sync / get_registry.
    if obj == 1 {
        let mut pos = 0usize;
        match opcode {
            0 => {
                // sync(new_id) → wl_callback.done(new_id, 0); DEFERRED so
                // injected commands land before the roundtrip completes.
                let cb = read_u32(body, &mut pos);
                pending_dones.push(cb);
            }
            1 => {
                // get_registry(new_id) → advertise the two globals
                let reg = read_u32(body, &mut pos);
                shared.lock().unwrap().registry = Some(reg);
                let mut out = Vec::new();
                // Two outputs (two gamma controls) + the manager global.
                for name in 1..=2u32 {
                    let mut args = u32_arg(name);
                    args.extend(str_arg("wl_output"));
                    args.extend(u32_arg(1));
                    out.extend(event(reg, 0, &args));
                }
                let mut args = u32_arg(3);
                args.extend(str_arg("zwlr_gamma_control_manager_v1"));
                args.extend(u32_arg(1));
                out.extend(event(reg, 0, &args));
                let _ = stream.write_all(&out);
            }
            _ => {}
        }
        return;
    }

    let mut log = shared.lock().unwrap();
    if log.registry == Some(obj) && opcode == 0 {
        // wl_registry.bind(name, interface, version, new_id)
        let mut pos = 0usize;
        let _name = read_u32(body, &mut pos);
        let iface = read_str(body, &mut pos);
        let _version = read_u32(body, &mut pos);
        let id = read_u32(body, &mut pos);
        match iface.as_str() {
            "wl_output" => {
                log.outputs.push(id);
                let mut out = Vec::new();
                let mut geom = i32_arg(0);
                geom.extend(i32_arg(0));
                geom.extend(i32_arg(1920));
                geom.extend(i32_arg(1080));
                geom.extend(i32_arg(0));
                geom.extend(str_arg("mock"));
                geom.extend(str_arg("mock"));
                geom.extend(i32_arg(0));
                out.extend(event(id, 0, &geom));
                let mut mode = u32_arg(1);
                mode.extend(i32_arg(1920));
                mode.extend(i32_arg(1080));
                mode.extend(i32_arg(60000));
                out.extend(event(id, 1, &mode));
                out.extend(event(id, 2, &[]));
                let _ = stream.write_all(&out);
            }
            "zwlr_gamma_control_manager_v1" => log.managers.push(id),
            _ => {}
        }
    } else if log.managers.contains(&obj) {
        match opcode {
            0 => {
                // get_gamma_control(new_id, output): the FIRST control
                // ever sizes immediately; later ones size late, on command.
                let mut pos = 0usize;
                let id = read_u32(body, &mut pos);
                let reply = if log.controls.is_empty() {
                    Some(event(id, 0, &u32_arg(256)))
                } else {
                    None
                };
                log.wire.push(('C', id));
                log.controls.push(id);
                drop(log);
                if let Some(msg) = reply {
                    let _ = stream.write_all(&msg);
                }
            }
            1 => log.destroys.push(obj), // manager.destroy
            _ => {}
        }
    } else if log.controls.contains(&obj) {
        // Request opcodes number the interface's requests in declaration
        // order: set_gamma = 0, destroy = 1.
        match opcode {
            0 => {
                // set_gamma(fd): the LUT arrives as SCM_RIGHTS, body empty.
                let Some(fd) = fds.pop_front() else { return };
                let mut file = std::fs::File::from(fd);
                let mut bytes = Vec::new();
                let _ = file.read_to_end(&mut bytes);
                log.ramps.push((obj, bytes));
            }
            1 => {
                log.wire.push(('D', obj));
                log.destroys.push(obj)
            } // control.destroy
            _ => {}
        }
    }
}

fn run_mock(
    mut stream: UnixStream,
    shared: SharedLog,
    cmds: Receiver<Cmd>,
    done: Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    // SCM_RIGHTS descriptors arrive in message order: a set_gamma must
    // consume the FRONT of the queue (FIFO), never the newest one.
    let mut fds: VecDeque<OwnedFd> = VecDeque::new();
    let mut dones = Vec::new();
    let mut buf = vec![0u8; 16384];
    let deadline = Instant::now() + Duration::from_secs(30);
    'outer: while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
        // Serve the test's commands before (and after) every read: with no
        // client traffic the only wakeups are read timeouts, so this is the
        // only chance to see injected commands.
        loop {
            match cmds.try_recv() {
                Ok(cmd) => {
                    let ids = shared.lock().unwrap().controls.clone();
                    let msg = match cmd {
                        Cmd::SizeSecond(size) => {
                            ids.get(1).map(|&id| event(id, 0, &u32_arg(size)))
                        }
                        Cmd::FailFirst => ids.first().map(|&id| event(id, 1, &[])),
                        Cmd::FailSecond => ids.get(1).map(|&id| event(id, 1, &[])),
                        Cmd::SizeLast(size) => {
                            ids.last().map(|&id| event(id, 0, &u32_arg(size)))
                        }
                        Cmd::AddOutput => {
                            let reg = shared.lock().unwrap().registry;
                            reg.map(|reg| event(reg, 0, &advertise_output(4)))
                        }
                    };
                    if let Some(msg) = msg {
                        let _ = stream.write_all(&msg);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'outer,
            }
        }
        // Read whatever the client sent, file descriptors included.
        let mut iov = [std::io::IoSliceMut::new(&mut buf)];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ctrl = RecvAncillaryBuffer::new(&mut space);
        let n = match rustix::net::recvmsg(&stream, &mut iov, &mut ctrl, RecvFlags::empty()) {
            Ok(m) => m.bytes,
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        };
        for msg in ctrl.drain() {
            if let RecvAncillaryMessage::ScmRights(iter) = msg {
                fds.extend(iter);
            }
        }
        if n == 0 {
            break; // client hung up
        }
        // Parse every complete message in the batch.
        let mut pos = 0usize;
        while pos + 8 <= n {
            let obj = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            let word = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().unwrap());
            let opcode = (word & 0xffff) as u16;
            let size = (word >> 16) as usize;
            if size < 8 || pos + size > n {
                break;
            }
            let body = buf[pos + 8..pos + size].to_vec();
            handle_message(&mut stream, &shared, &mut fds, &mut dones, obj, opcode, &body);
            pos += size;
        }
        // Injected commands land BEFORE the deferred done replies, so a
        // roundtrip deterministically dispatches every injected event.
        loop {
            match cmds.try_recv() {
                Ok(cmd) => {
                    let ids = shared.lock().unwrap().controls.clone();
                    let msg = match cmd {
                        Cmd::SizeSecond(size) => {
                            ids.get(1).map(|&id| event(id, 0, &u32_arg(size)))
                        }
                        Cmd::FailFirst => ids.first().map(|&id| event(id, 1, &[])),
                        Cmd::FailSecond => ids.get(1).map(|&id| event(id, 1, &[])),
                        Cmd::SizeLast(size) => {
                            ids.last().map(|&id| event(id, 0, &u32_arg(size)))
                        }
                        Cmd::AddOutput => {
                            let reg = shared.lock().unwrap().registry;
                            reg.map(|reg| event(reg, 0, &advertise_output(4)))
                        }
                    };
                    if let Some(msg) = msg {
                        let _ = stream.write_all(&msg);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {}
            }
        }
        for cb in std::mem::take(&mut dones) {
            let _ = stream.write_all(&event(cb, 0, &u32_arg(0)));
        }
    }
}

/// The client-side state: sctk registry + output state wired exactly
/// like the Shell, plus the rig under test.
struct TestState {
    registry_state: RegistryState,
    output_state: OutputState,
    gamma: GammaRig,
}

impl OutputHandler for TestState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {
    }
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_output::WlOutput,
    ) {
    }
}

delegate_registry!(TestState);

impl ProvidesRegistryState for TestState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_dispatch2!(TestState);

impl Dispatch<ZwlrGammaControlManagerV1, ()> for TestState {
    fn event(
        _state: &mut TestState,
        _proxy: &ZwlrGammaControlManagerV1,
        _event: <ZwlrGammaControlManagerV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<TestState>,
    ) {
    }
}

impl Dispatch<ZwlrGammaControlV1, ()> for TestState {
    fn event(
        state: &mut TestState,
        proxy: &ZwlrGammaControlV1,
        event: ControlEvent,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<TestState>,
    ) {
        let (registry, outputs) = (&state.registry_state, &state.output_state);
        state.gamma.proxy_event(proxy, event, registry, outputs, qh);
    }
}

/// Puts the mock down no matter how the test body exits.
struct DoneOnDrop(Arc<AtomicBool>);
impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// The end-to-end proof: acquisition creates controls, `gamma_size`
/// events make them usable, `set_gamma` descriptors carry the exact
/// neutral ramps; a late-sized control receives the CURRENT applied
/// level; one failed output never silences the survivor; teardown
/// destroys each object exactly once (no double destroy); the next
/// gesture re-acquires fresh.
#[test]
fn mock_server_proves_acquisition_event_and_set_gamma_end_to_end() {
    let shared: SharedLog = Arc::new(Mutex::new(MockLog::default()));
    let done = Arc::new(AtomicBool::new(false));
    let _done_guard = DoneOnDrop(done.clone());
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Cmd>();
    let (client, server) = UnixStream::pair().expect("socketpair");
    let server = {
        let shared = shared.clone();
        let done = done.clone();
        thread::spawn(move || run_mock(server, shared, cmd_rx, done))
    };

    // The real client stack, against the mock only.
    let conn = Connection::from_socket(client).expect("client connection");
    let (globals, mut queue) =
        wayland_client::globals::registry_queue_init(&conn).expect("registry init");
    let qh = queue.handle();
    let mut state = TestState {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        gamma: GammaRig::new(),
    };
    let snap = |shared: &SharedLog| -> MockLog { shared.lock().unwrap().clone() };

    queue.roundtrip(&mut state).expect("initial roundtrip");

    // LAZY ACQUISITION: the first gesture binds the manager and creates
    // one control per output; the first control sizes at once.
    state
        .gamma
        .begin(&state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");
    let after_acquire = snap(&shared);
    assert_eq!(
        after_acquire.managers.len(),
        1,
        "the manager global was bound"
    );
    assert_eq!(
        after_acquire.controls.len(),
        2,
        "one control per advertised output"
    );

    // EVENT → SET_GAMMA: a motion applies the value on the sized control.
    assert_eq!(
        {
            state
                .gamma
                .target(50.0, &state.registry_state, &state.output_state, &qh);
            queue.roundtrip(&mut state).expect("roundtrip");
        },
        (),
    );
    std::thread::sleep(Duration::from_millis(20)); // step past the pace window
    let ramps = snap(&shared).ramps.clone();
    assert_eq!(
        ramps,
        vec![(after_acquire.controls[0], ramp_bytes(256, 50))],
        "gamma_size made the control usable; set_gamma carried the exact 50% LUT"
    );

    // LATE SIZING: the second control answers now and must receive the
    // CURRENT applied level (50%), not the compositor's native ramp.
    cmd_tx.send(Cmd::SizeSecond(512)).unwrap();
    // The mock serves commands between its (short) read timeouts; give
    // it one cycle to deliver the late gamma_size before dispatching,
    // then one more cycle so the triggered set_gammas are recorded.
    std::thread::sleep(Duration::from_millis(100));
    queue.roundtrip(&mut state).expect("roundtrip");
    queue.roundtrip(&mut state).expect("settle roundtrip");
    let ramps = snap(&shared).ramps.clone();
    assert_eq!(
        ramps.len(),
        3,
        "the rewritten ready output plus the late one"
    );
    assert_eq!(ramps[1], (after_acquire.controls[0], ramp_bytes(256, 50)));
    assert_eq!(ramps[2], (after_acquire.controls[1], ramp_bytes(512, 50)));

    // ONE FAILED OUTPUT: the compositor refuses the first control; the
    // survivor keeps receiving the live value.
    cmd_tx.send(Cmd::FailFirst).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    queue.roundtrip(&mut state).expect("roundtrip");
    std::thread::sleep(Duration::from_millis(20));
    state
        .gamma
        .target(70.0, &state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");
    let after = snap(&shared);
    let ramps = after.ramps.clone();
    assert_eq!(ramps.len(), 4, "only the survivor was written");
    assert_eq!(ramps[3], (after_acquire.controls[1], ramp_bytes(512, 70)));
    let destroys = after.destroys.clone();
    assert_eq!(
        destroys,
        vec![after_acquire.controls[0]],
        "the failed control was destroyed exactly once"
    );

    // The survivor keeps the rig healthy: a new gesture does NOT churn
    // it, but the refused output IS retried fresh (R3) — REORDERED. Its
    // (late) gamma_size sizes it, which applies the CURRENT level (70)
    // to both, each with its OWN size's LUT.
    state
        .gamma
        .begin(&state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");
    cmd_tx.send(Cmd::SizeLast(256)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    queue.roundtrip(&mut state).expect("roundtrip");
    queue.roundtrip(&mut state).expect("settle roundtrip");
    let after = snap(&shared);
    assert_eq!(
        after.managers.len(),
        1,
        "persistent controls: no churn while one output works"
    );
    assert_eq!(after.controls.len(), 3);
    let ids = snap(&shared).controls.clone();
    let ramps = after.ramps.clone();
    assert_eq!(
        ramps[4..],
        [
            (ids[1], ramp_bytes(512, 70)),
            (ids[2], ramp_bytes(256, 70)),
        ][..]
    );
    // HEALTHY-ONLY reconciliation: a further gesture finds nothing to
    // reconcile — zero wire churn.
    state
        .gamma
        .begin(&state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");
    let after = snap(&shared);
    assert_eq!(after.controls.len(), 3, "no new controls");
    assert_eq!(after.managers.len(), 1, "no rebind");
    assert_eq!(after.destroys.len(), 1, "no destroys by this gesture");
    assert_eq!(after.ramps.len(), 6, "no rewrites");

    // Now the LAST control dies too: the whole gesture fails, and the
    // next gesture must recover — one destroy per object (the failed
    // control is never re-destroyed).
    cmd_tx.send(Cmd::FailSecond).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    queue.roundtrip(&mut state).expect("roundtrip");
    queue.roundtrip(&mut state).expect("settle roundtrip");
    let after = snap(&shared);
    assert_eq!(
        &after.destroys[1..],
        &[after_acquire.controls[1]],
        "the second control was destroyed exactly once"
    );

    // RE-ACQUISITION (R3 reconciliation): the manager binding persists,
    // nothing more is destroyed, and both outputs are retried fresh.
    state
        .gamma
        .begin(&state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");
    queue.roundtrip(&mut state).expect("settle roundtrip");
    let after = snap(&shared);
    let destroys = after.destroys.clone();
    assert_eq!(
        &destroys[1..],
        &[after_acquire.controls[1]],
        "teardown destroyed the surviving control and the old manager, once each"
    );
    assert_eq!(
        destroys
            .iter()
            .filter(|&&id| id == after_acquire.controls[0])
            .count(),
        1,
        "NO DOUBLE DESTROY of the failed control"
    );
    assert_eq!(
        after.managers.len(),
        1,
        "the next gesture bound a fresh manager"
    );
    assert_eq!(
        after.controls.len(),
        4,
        "fresh controls for the fresh gesture"
    );

    done.store(true, Ordering::SeqCst);
    let _ = server.join();
}

/// R3-001 regression on the wire: a LOCALLY failed control (invalid
/// gamma_size here) dies without a destroy — the zombie still owns the
/// output's exclusive gamma — so the next gesture must destroy the
/// still-live dead proxy BEFORE requesting the replacement control, or
/// the compositor refuses the new one forever. Asserts the wire order
/// (create → destroy → create), that the local failure itself sends no
/// destroy, and the final ramp on every recovered output.
#[test]
fn local_failure_destroys_zombie_before_replacement() {
    let shared: SharedLog = Arc::new(Mutex::new(MockLog::default()));
    let done = Arc::new(AtomicBool::new(false));
    let _done_guard = DoneOnDrop(done.clone());
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Cmd>();
    let (client, server) = UnixStream::pair().expect("socketpair");
    let server = {
        let shared = shared.clone();
        let done = done.clone();
        thread::spawn(move || run_mock(server, shared, cmd_rx, done))
    };
    let conn = Connection::from_socket(client).expect("client connection");
    let (globals, mut queue) =
        wayland_client::globals::registry_queue_init(&conn).expect("registry init");
    let qh = queue.handle();
    let mut state = TestState {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        gamma: GammaRig::new(),
    };
    let snap = |shared: &SharedLog| -> MockLog { shared.lock().unwrap().clone() };
    queue.roundtrip(&mut state).expect("initial roundtrip");

    // Acquisition: the first output sizes at once; the second stays
    // unsized, and its FIRST gamma_size is 0 — a LOCALLY invalid ramp size.
    state.gamma.begin(&state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");
    let ids = snap(&shared).controls.clone();
    assert_eq!(ids.len(), 2, "two outputs, two controls");

    // The local failure must NOT touch the wire: no destroy of the zombie.
    cmd_tx.send(Cmd::SizeSecond(0)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    queue.roundtrip(&mut state).expect("roundtrip");
    queue.roundtrip(&mut state).expect("settle roundtrip");
    let after = snap(&shared);
    assert_eq!(after.destroys, Vec::<u32>::new(), "local failure sends no destroy");
    assert_eq!(after.wire, vec![('C', ids[0]), ('C', ids[1])]);

    // A motion while the zombie holds the second output: the level
    // reaches only the healthy control.
    state.gamma.target(50.0, &state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");

    // RECOVERY: the next gesture destroys the still-live zombie BEFORE
    // requesting the replacement control (wire order), then the fresh
    // control sizes and the applied level reaches every output.
    state.gamma.begin(&state.registry_state, &state.output_state, &qh);
    queue.roundtrip(&mut state).expect("roundtrip");
    queue.roundtrip(&mut state).expect("settle roundtrip");
    let after = snap(&shared);
    let ids = snap(&shared).controls.clone(); // now includes the replacement
    assert_eq!(
        after.wire,
        vec![('C', ids[0]), ('C', ids[1]), ('D', ids[1]), ('C', ids[2])],
        "destroy the zombie before the replacement acquisition"
    );
    assert_eq!(after.destroys, vec![ids[1]], "the zombie was destroyed exactly once");
    cmd_tx.send(Cmd::SizeLast(256)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    queue.roundtrip(&mut state).expect("roundtrip");
    queue.roundtrip(&mut state).expect("settle roundtrip");
    // FINAL RAMP: the applied level (50) on every recovered output, each
    // at its OWN size's LUT.
    assert_eq!(
        snap(&shared).ramps,
        vec![
            // the motion while the zombie held the second output:
            (ids[0], ramp_bytes(256, 50)),
            // the recovery's sized apply: the CURRENT level (50) reaches
            // every ready control, each at its OWN size's LUT:
            (ids[0], ramp_bytes(256, 50)),
            (ids[2], ramp_bytes(256, 50)),
        ]
    );

    done.store(true, Ordering::SeqCst);
    let _ = server.join();
}
