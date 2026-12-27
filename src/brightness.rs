//! F13 T1 S1-S4: native brightness via the Niri-advertised
//! `zwlr_gamma_control_manager_v1`, replacing the kill-and-restart gammastep
//! shell pattern that made the value drift and flicker on release.
//!
//! The DECISION layer (`GammaState`) is pure and drives everything: it turns
//! gestures (target/commit), the 16ms pace tick, `gamma_size` answers and
//! `failed`/`finished` events into one `Step`. The EXECUTION layer
//! (`GammaRig`) owns the proxies and executes the steps. Tests drive the
//! decision layer without any Wayland connection; the ramps and their memfd
//! packaging are tested offline against `memfd_create` itself.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
use smithay_client_toolkit::output::OutputState;
use smithay_client_toolkit::registry::RegistryState;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::gamma_control::v1::client::zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1;
use wayland_protocols_wlr::gamma_control::v1::client::zwlr_gamma_control_v1::{
    Event as ControlEvent, ZwlrGammaControlV1,
};

/// Frame pace for live dragging: at most one gamma write per display frame.
pub const PACE: Duration = Duration::from_millis(16);

/// Hard cap on the accepted `gamma_size`: a ramp is `3 × size` u16 entries,
/// so the bound keeps one write under 384 KiB however the compositor answers.
pub const MAX_GAMMA_SIZE: u32 = 1 << 16;

/// One gesture event, resolved against the decision state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// Nothing to do (or a write that would be a no-op/duplicate).
    Idle,
    /// Bind the manager and create one control per output (lazy).
    Acquire,
    /// Push this percent (0..=100) to every ready control now.
    Apply(f32),
}

/// Per-output ramp state as seen by the decision layer (pure).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RampState {
    /// `gamma_size` has not answered yet.
    Sizing,
    /// Usable, with the advertised ramp size.
    Ready(u32),
    /// `failed`/`finished`/write error: dead until the next re-acquisition.
    Dead,
}

/// The neutral RGB linear ramp: `size` entries per channel, all three
/// channels identical, `value_pct` 0..=100. Integer math keeps 100% an exact
/// identity ramp (the standard `i × 65535 / (size-1)` ladder).
pub fn ramp_bytes(size: usize, value_pct: u32) -> Vec<u8> {
    let pct = value_pct.clamp(0, 100);
    let mut buf = Vec::with_capacity(size * 6);
    for _ in 0..3 {
        for i in 0..size {
            let base = if size <= 1 {
                65535u32
            } else {
                (i as u32 * 65535) / (size as u32 - 1)
            };
            let v = (base * pct / 100).min(65535) as u16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
    }
    buf
}

/// Packages one ramp into a fresh sealed memfd, rewound to its start, ready
/// for `set_gamma`. The protocol wants the whole LUT in one descriptor:
/// red, then green, then blue, each `size` little-endian u16 entries.
fn gamma_fd(size: usize, value_pct: u32) -> std::io::Result<OwnedFd> {
    let bytes = ramp_bytes(size, value_pct);
    let fd = memfd_create(
        "oh-shell-gamma",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    let mut file = File::from(fd);
    file.write_all(&bytes)?;
    // The passed descriptor shares this offset; compositor readers see it.
    file.seek(SeekFrom::Start(0))?;
    // Best effort: once sealed, nothing can resize or rewrite the table.
    let _ = fcntl_add_seals(
        &file,
        SealFlags::GROW | SealFlags::SHRINK | SealFlags::WRITE,
    );
    Ok(file.into())
}

/// The decision state. `failed` latches within one gesture (a failed control
/// is never retried mid-gesture and never reports a fake success);
/// `begin()` clears it so the next gesture retries acquisition.
#[derive(Debug, Default)]
pub struct GammaState {
    /// Parallel to [`GammaRig::controls`].
    controls: Vec<RampState>,
    acquired: bool,
    failed: bool,
    /// Latest requested value not yet applied (pace window or sizing).
    pending: Option<f32>,
    /// Value currently pushed to the surviving ready controls.
    applied: Option<f32>,
    /// Earliest allowed next write (16ms after the last one).
    pace_due: Option<Instant>,
}

impl GammaState {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new drag starts: clear the failure latch so acquisition retries,
    /// and re-acquire when nothing usable survives from earlier gestures.
    pub fn begin(&mut self) -> Step {
        self.failed = false;
        if !self.acquired || self.controls.iter().all(|c| *c == RampState::Dead) {
            self.controls.clear();
            self.applied = None;
            return Step::Acquire;
        }
        Step::Idle
    }

    /// A gesture's reconciled control set landed (R3): the applied level
    /// is KEPT so a late-sized control still receives it via
    /// [`GammaState::sized`].
    pub fn mark_acquired(&mut self, controls: Vec<RampState>) {
        self.controls = controls;
        self.acquired = true;
        self.failed = false;
        self.pace_due = None;
    }

    /// A motion during a drag: latest-only, frame-paced.
    pub fn target(&mut self, v: f32, now: Instant) -> Step {
        if self.failed {
            // Honest skip: no write and no re-acquisition this gesture.
            self.pending = None;
            return Step::Idle;
        }
        if !self.acquired {
            // Lazy acquisition: the first user change binds everything.
            self.pending = Some(v);
            return Step::Acquire;
        }
        if self.applied == Some(v) {
            self.pending = None;
            return Step::Idle;
        }
        self.pending = Some(v);
        match self.pace_due {
            Some(due) if now < due => Step::Idle,
            _ => self.apply(v, now),
        }
    }

    /// Release: the final value applies immediately, bypassing the pace
    /// window, and never duplicates a value already on screen. Before the
    /// ramp size is known it is retained through the async `gamma_size`.
    pub fn commit(&mut self, v: f32, now: Instant) -> Step {
        if self.failed {
            self.pending = None;
            return Step::Idle;
        }
        if !self.acquired {
            self.pending = Some(v);
            return Step::Acquire;
        }
        if self.applied == Some(v) {
            self.pending = None;
            self.pace_due = None;
            return Step::Idle;
        }
        self.pending = Some(v);
        self.apply(v, now)
    }

    /// The drag timer's 16ms tick: flush the latest pending value when due.
    pub fn pace_tick(&mut self, now: Instant) -> Step {
        if self.failed {
            self.pending = None;
            return Step::Idle;
        }
        let due_ok = self.pace_due.is_none_or(|due| now >= due);
        match (self.pending, due_ok) {
            (Some(v), true) => self.apply(v, now),
            _ => Step::Idle,
        }
    }

    /// `gamma_size` answered for control `i`. An unusable size (0, or above
    /// the bounded cap) kills the control and fails the gesture. When the
    /// last sizing answer completes the set, any pending value — including
    /// a retained release commit — applies immediately.
    pub fn sized(&mut self, i: usize, size: u32, now: Instant) -> Step {
        let Some(slot) = self.controls.get_mut(i) else {
            return Step::Idle;
        };
        if *slot == RampState::Dead {
            return Step::Idle;
        }
        if size == 0 || size > MAX_GAMMA_SIZE {
            return self.fail(i);
        }
        *slot = RampState::Ready(size);
        // Whatever the user wants right now — a pending gesture value, or
        // the level already applied to earlier-ready outputs — goes to
        // every ready control as soon as one more sizing answer lands. A
        // control that sizes late must not be left at the native ramp.
        let want = self.pending.or(self.applied);
        if let Some(v) = want {
            if self.usable_ready() {
                return self.apply(v, now);
            }
        }
        Step::Idle
    }

    /// Whether at least one control is sized and usable.
    fn usable_ready(&self) -> bool {
        self.controls
            .iter()
            .any(|c| matches!(c, RampState::Ready(_)))
    }

    /// `failed`/`finished` for control `i`: the compositor refused or took
    /// the control. The gesture fails; the next gesture re-acquires.
    pub fn dead(&mut self, i: usize) -> Step {
        self.fail(i)
    }

    /// A ramp write failed for control `i`: same failure contract, logged by
    /// the rig. Never reported as applied.
    pub fn write_failed(&mut self, i: usize) {
        self.fail(i);
    }

    /// Whether a pending value awaits the pace timer (arms/drops it).
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the pace timer has real work: a pending value sitting on at
    /// least one READY control. A value retained solely for async
    /// `gamma_size` is served by the sized event itself — the timer must
    /// drop instead of spinning while sizing completes.
    pub fn pace_relevant(&self) -> bool {
        self.pending.is_some() && self.usable_ready()
    }

    /// Whether the gesture failed outright (nothing usable remains).
    pub fn is_failed(&self) -> bool {
        self.failed
    }

    /// Ready controls as (index, ramp size) pairs, in rig order.
    pub fn ready(&self) -> Vec<(usize, u32)> {
        self.controls
            .iter()
            .enumerate()
            .filter_map(|(i, c)| match c {
                RampState::Ready(size) => Some((i, *size)),
                _ => None,
            })
            .collect()
    }

    /// The write path shared by target/commit/tick/sizing completion.
    fn apply(&mut self, v: f32, now: Instant) -> Step {
        let ready = self
            .controls
            .iter()
            .any(|c| matches!(c, RampState::Ready(_)));
        if !ready {
            return Step::Idle; // pending is retained for the late gamma_size
        }
        self.applied = Some(v);
        self.pending = None;
        self.pace_due = Some(now + PACE);
        Step::Apply(v)
    }

    /// Kill control `i`. Surviving outputs keep the gesture alive: the
    /// failed output alone must not suppress the good ones. The gesture
    /// only fails globally — pending dropped, no further writes — when no
    /// usable control remains.
    fn fail(&mut self, i: usize) -> Step {
        if let Some(slot) = self.controls.get_mut(i) {
            *slot = RampState::Dead;
        }
        if !self.usable() {
            self.fail_all();
        }
        Step::Idle
    }

    /// Whether at least one control can still carry a ramp.
    fn usable(&self) -> bool {
        self.controls.iter().any(|c| *c != RampState::Dead)
    }

    /// Latch the gesture as failed without touching control state (used
    /// when acquisition itself cannot happen, e.g. the protocol is absent).
    fn fail_all(&mut self) {
        self.failed = true;
        self.pending = None;
        self.pace_due = None;
    }
}

/// One live control: the output it dims and its protocol object. The
/// output identity drives reconciliation (R3): which controls survive,
/// which outputs are missing, which entries went stale.
#[derive(Debug)]
struct GammaControl {
    output: wayland_client::protocol::wl_output::WlOutput,
    ctrl: ZwlrGammaControlV1,
}

/// The execution layer: persistent per-output controls acquired lazily on
/// the first user change, driven by [`GammaState`] steps.
#[derive(Debug, Default)]
pub struct GammaRig {
    state: GammaState,
    manager: Option<ZwlrGammaControlManagerV1>,
    controls: Vec<GammaControl>,
}

impl GammaRig {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the pace timer has work (pending value on a ready control).
    pub fn pace_relevant(&self) -> bool {
        self.state.pace_relevant()
    }

    /// A gesture start (the press on the slider): reconcile the controls
    /// against the CURRENT outputs (R3) — healthy mappings kept untouched,
    /// stale ones dropped (destroyed once), dead or missing outputs
    /// retried fresh. The manager binding persists across gestures.
    pub fn begin<S: GammaClient + 'static>(
        &mut self,
        registry: &RegistryState,
        outputs: &OutputState,
        qh: &QueueHandle<S>,
    ) {
        // Pair every old control with its recorded health BEFORE removing
        // anything: removing from self.controls shifts indices while the
        // state's parallel health vec stays put, so a later output would
        // be classified — and later written — with the WRONG control's
        // health. The pair travels together, never by index.
        let mut old: Vec<(GammaControl, RampState)> = self
            .controls
            .drain(..)
            .zip(self.state.controls.drain(..))
            .collect();
        let mut ramps = Vec::new();
        let mut kept = Vec::new();
        let mut wants = Vec::new();
        for out in outputs.outputs() {
            let pos = old.iter().position(|(control, _)| control.output == out);
            let (control, ramp) = match pos {
                Some(p) => old.remove(p),
                None => {
                    // An output without any control (new monitor): acquire.
                    wants.push(out.clone());
                    continue;
                }
            };
            match ramp {
                // Dead: retry with a fresh control. A compositor-failed
                // proxy is already destroyed; a LOCALLY failed one (invalid
                // size, memfd error) is still live and still owns the
                // output's exclusive gamma — destroy it here, or the
                // compositor refuses every replacement forever.
                RampState::Dead => {
                    if control.ctrl.is_alive() {
                        control.ctrl.destroy();
                    }
                    wants.push(out.clone());
                }
                // Healthy (Ready or still sizing): retained untouched.
                _ => {
                    ramps.push(ramp);
                    kept.push(control);
                }
            }
        }
        // Whatever pairs remain map to outputs that no longer exist: stale
        // — destroyed once (dead proxies are already gone).
        for (control, _) in &old {
            if control.ctrl.is_alive() {
                control.ctrl.destroy();
            }
        }
        // Install BOTH vectors on every path — full health, bind refusal,
        // no outputs, retained and fresh alike: state ramps mirror rig
        // controls index-for-index (proxy_event looks up self.controls).
        let retained = ramps.clone();
        ramps.extend(std::iter::repeat(RampState::Sizing).take(wants.len()));
        self.state.mark_acquired(ramps);
        self.controls = kept;
        if wants.is_empty() {
            // Fully healthy: zero churn, no recursion, nothing to create.
            return;
        }
        let manager = match self.manager.take() {
            Some(manager) => manager,
            None => match registry.bind_one::<ZwlrGammaControlManagerV1, S, _>(qh, 1..=1, ()) {
                Ok(manager) => manager,
                Err(err) => {
                    eprintln!(
                        "oh-shell brightness: zwlr_gamma_control_manager_v1 unavailable: {err}"
                    );
                    // Bind refusal: mirror the retained-only set (the pads
                    // for the uncreated controls are dropped) so both
                    // vectors stay aligned, then latch honestly.
                    self.state.mark_acquired(retained);
                    self.state.fail_all();
                    return;
                }
            },
        };
        for out in &wants {
            let ctrl = manager.get_gamma_control(out, qh, ());
            self.controls.push(GammaControl { output: out.clone(), ctrl });
        }
        if self.controls.is_empty() {
            eprintln!("oh-shell brightness: no outputs to control yet");
            self.state.fail_all();
        }
        self.manager = Some(manager);
    }

    /// A motion during the drag: latest-only, frame-paced live updates.
    pub fn target<S: GammaClient + 'static>(
        &mut self,
        v: f32,
        registry: &RegistryState,
        outputs: &OutputState,
        qh: &QueueHandle<S>,
    ) {
        let step = self.state.target(v, Instant::now());
        self.run(step, registry, outputs, qh);
    }

    /// Release: the final value applies immediately.
    pub fn commit<S: GammaClient + 'static>(
        &mut self,
        v: f32,
        registry: &RegistryState,
        outputs: &OutputState,
        qh: &QueueHandle<S>,
    ) {
        let step = self.state.commit(v, Instant::now());
        self.run(step, registry, outputs, qh);
    }

    /// The drag timer's 16ms tick.
    pub fn pace_tick<S: GammaClient + 'static>(
        &mut self,
        registry: &RegistryState,
        outputs: &OutputState,
        qh: &QueueHandle<S>,
    ) {
        let step = self.state.pace_tick(Instant::now());
        self.run(step, registry, outputs, qh);
    }

    /// Dispatches one `zwlr_gamma_control_v1` event into the decision layer.
    pub fn proxy_event<S: GammaClient + 'static>(
        &mut self,
        proxy: &ZwlrGammaControlV1,
        event: ControlEvent,
        registry: &RegistryState,
        outputs: &OutputState,
        qh: &QueueHandle<S>,
    ) {
        let idx = self.controls.iter().position(|c| &c.ctrl == proxy);
        let step = match (event, idx) {
            (ControlEvent::GammaSize { size }, Some(i)) => {
                self.state.sized(i, size, Instant::now())
            }
            (ControlEvent::Failed, Some(i)) => {
                // gammastep holds the output, or the compositor refused the
                // control: honest failure, retry on the next gesture.
                eprintln!("oh-shell brightness: gamma control failed on one output");
                let _ = proxy.destroy();
                self.state.dead(i)
            }
            _ => Step::Idle,
        };
        self.run(step, registry, outputs, qh);
    }

    /// Executes one decision step. (`Acquire` is handled by `begin`'s
    /// reconciliation — creation is never triggered mid-gesture.)
    pub fn run<S: GammaClient + 'static>(
        &mut self,
        step: Step,
        registry: &RegistryState,
        outputs: &OutputState,
        qh: &QueueHandle<S>,
    ) {
        match step {
            Step::Idle => {}
            Step::Acquire => self.begin(registry, outputs, qh),
            Step::Apply(v) => self.apply(v),
        }
    }

    /// Writes the neutral linear ramp to every ready control. A failed
    /// write marks that control dead (no fake success) but leaves the
    /// other outputs dimmed.
    fn apply(&mut self, v: f32) {
        let pct = v.round().clamp(0.0, 100.0) as u32;
        for (i, size) in self.state.ready() {
            let fd = match gamma_fd(size as usize, pct) {
                Ok(fd) => fd,
                Err(err) => {
                    eprintln!("oh-shell brightness: cannot build the ramp: {err}");
                    self.state.write_failed(i);
                    continue;
                }
            };
            let Some(ctrl) = self.controls.get(i).map(|c| c.ctrl.clone()) else {
                continue;
            };
            // The protocol applies on set_gamma; write errors surface as a
            // later `failed` event (handled above).
            ctrl.set_gamma(fd.as_fd());
        }
    }
}

impl Dispatch<ZwlrGammaControlManagerV1, ()> for crate::Shell {
    fn event(
        _state: &mut crate::Shell,
        _proxy: &ZwlrGammaControlManagerV1,
        _event: <ZwlrGammaControlManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<crate::Shell>,
    ) {
        // The manager interface has no events.
    }
}

impl Dispatch<ZwlrGammaControlV1, ()> for crate::Shell {
    fn event(
        state: &mut crate::Shell,
        proxy: &ZwlrGammaControlV1,
        event: ControlEvent,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<crate::Shell>,
    ) {
        let (registry, outputs) = (&state.registry_state, &state.output_state);
        state.gamma.proxy_event(proxy, event, registry, outputs, qh);
    }
}

/// Everything a Wayland client state needs to drive the gamma rig: dispatch
/// for both gamma interfaces. The Shell implements both; so does the mock
/// server test's state.
pub trait GammaClient:
    Dispatch<ZwlrGammaControlManagerV1, ()> + Dispatch<ZwlrGammaControlV1, ()>
{
}

impl<S> GammaClient for S where
    S: Dispatch<ZwlrGammaControlManagerV1, ()> + Dispatch<ZwlrGammaControlV1, ()>
{
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T0 at test start; gestures advance it by whole milliseconds.
    struct T0;
    impl T0 {
        fn at(&self, ms: u64) -> Instant {
            Instant::now() + Duration::from_millis(ms)
        }
    }

    /// Reproduction of the old release bug, in isolation: the pending-flag
    /// machine transcribed from the pre-fix main.rs (store → flag, 500ms
    /// tick → spawn, release → re-arm). This is the observable behavior the
    /// fix replaces — the private-fake gammastep pattern, modeled, with no
    /// live operations.
    #[test]
    fn old_machine_reproduces_the_release_bugs() {
        let t = T0;
        #[derive(Debug, Default)]
        struct OldMachine {
            value: f32,
            pending: bool,
            spawned: Vec<f32>,
        }
        impl OldMachine {
            fn target(&mut self, v: f32) {
                self.value = v;
                self.pending = true;
            }
            fn tick(&mut self) {
                if self.pending {
                    self.pending = false;
                    self.spawned.push(self.value);
                }
            }
            fn release(&mut self) {
                self.pending = true;
            }
        }
        let mut old = OldMachine::default();
        // A drag: 80 at t=0, the 500ms tick fires mid-drag (t=500), final
        // motion 50 at t=600, release at t=610.
        old.target(80.0);
        old.tick();
        old.target(50.0);
        old.release();
        old.tick();
        // BUG 1: the intermediate value 80 was spawned mid-drag (not
        // latest-only frame-paced).
        assert_eq!(old.spawned[0], 80.0, "stale mid-drag spawn");
        // BUG 2: the final value only spawns at the NEXT tick, up to 500ms
        // after release — never immediate.
        assert_eq!(
            old.spawned[1], 50.0,
            "release write is a later tick, not the release"
        );
        // BUG 3: a release AFTER the tick already applied the final value
        // spawns it AGAIN (the gammastep kill/restart flicker on release).
        old.target(70.0);
        old.tick(); // applied 70
        old.release(); // same value, already applied
        old.tick();
        assert_eq!(
            old.spawned.len(),
            4,
            "release duplicates the already-applied value"
        );
        assert_eq!(old.spawned[2], old.spawned[3], "duplicate release spawn");
    }

    /// S1/S3: live dragging is latest-only and frame-paced: intermediate
    /// values inside one 16ms window collapse; the latest value wins.
    #[test]
    fn dragging_is_latest_only_and_frame_paced() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Ready(256)]);
        // First motion applies at once (inside the pace budget), then three
        // motions within the same 16ms window collapse: the paced write
        // carries the LATEST value.
        assert_eq!(g.target(80.0, t.at(0)), Step::Apply(80.0));
        assert_eq!(
            g.target(30.0, t.at(4)),
            Step::Idle,
            "paced: inside the window"
        );
        assert_eq!(g.target(65.0, t.at(8)), Step::Idle);
        assert_eq!(g.target(45.0, t.at(12)), Step::Idle);
        assert_eq!(g.pace_tick(t.at(15)), Step::Idle, "not yet due: no write");
        assert_eq!(
            g.pace_tick(t.at(16)),
            Step::Apply(45.0),
            "one paced write, latest value"
        );
        // Nothing further is pending: the next tick is a no-op.
        assert_eq!(g.pace_tick(t.at(32)), Step::Idle, "no duplicate writes");
    }

    /// S2/S3: the final value applies immediately at release — not on a
    /// later tick — and never duplicates a value already on screen.
    #[test]
    fn commit_applies_the_final_value_immediately_on_release() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Ready(256)]);
        g.target(80.0, t.at(0));
        g.target(30.0, t.at(2)); // pending inside the pace window
        // Release lands mid-window: the pending final value must flush NOW.
        assert_eq!(
            g.commit(30.0, t.at(6)),
            Step::Apply(30.0),
            "immediate at release"
        );
        assert_eq!(
            g.pace_tick(t.at(22)),
            Step::Idle,
            "release already flushed the value"
        );
        // A release of the already-applied value is not a duplicate write.
        assert_eq!(g.commit(30.0, t.at(30)), Step::Idle, "no release duplicate");
    }

    /// S4: `gamma_size` may answer late; a value requested before the ramp
    /// size is known (including a release commit) is retained and applied
    /// the moment sizing completes.
    #[test]
    fn late_gamma_size_retains_the_release_value() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Sizing]);
        // The user drags and releases while sizing is still in flight.
        g.target(55.0, t.at(0));
        assert_eq!(
            g.commit(55.0, t.at(10)),
            Step::Idle,
            "cannot write before gamma_size"
        );
        // The (late) size answer completes the control: the retained release
        // value applies immediately, unprompted.
        assert_eq!(
            g.sized(0, 256, t.at(20)),
            Step::Apply(55.0),
            "release value survives async gamma_size"
        );
        assert_eq!(g.pace_tick(t.at(40)), Step::Idle);
    }

    /// S4: ramp writes are neutral (R=G=B), linear, and exact at 100%.
    #[test]
    fn ramps_are_neutral_rgb_linear_and_bounded() {
        let ramps = ramp_bytes(256, 100);
        assert_eq!(
            ramps.len(),
            256 * 2 * 3,
            "one u16 per entry, three channels"
        );
        let ch = |i: usize| -> u16 { u16::from_le_bytes([ramps[i * 2], ramps[i * 2 + 1]]) };
        // Identity at 100%: the standard integer identity ramp.
        assert_eq!(ch(0), 0);
        assert_eq!(ch(255), 65535);
        assert_eq!(ch(128), (128u32 * 65535 / 255) as u16);
        // Neutral: all three channels carry the same ramp.
        let (r, rest) = ramps.split_at(256 * 2);
        let (g, b) = rest.split_at(256 * 2);
        assert_eq!(r, g, "neutral: R == G");
        assert_eq!(g, b, "neutral: G == B");
        // Dimmed 20%: linear scale, never above the identity ramp.
        let dim = ramp_bytes(256, 20);
        let top = u16::from_le_bytes([dim[255 * 2], dim[255 * 2 + 1]]);
        assert_eq!(top, (65535u32 * 20 / 100) as u16);
        // Degenerate sizes stay bounded: 1-entry ramps and the size cap.
        assert_eq!(ramp_bytes(1, 100).len(), 6);
        let cap = ramp_bytes(MAX_GAMMA_SIZE as usize, 100).len();
        assert_eq!(cap, MAX_GAMMA_SIZE as usize * 6);
    }

    /// The memfd packaging is real: one sealed anonymous file, rewound to
    /// the start, exactly `3 × size` little-endian u16 entries.
    #[test]
    fn gamma_fd_is_a_sealed_memfd_carrying_the_whole_lut() {
        use std::io::Read as _;
        let size = 64usize;
        let fd = gamma_fd(size, 60).expect("memfd");
        let mut file = File::from(fd);
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).expect("read");
        assert_eq!(buf.len(), size * 6, "red+green+blue u16 entries");
        let want = ramp_bytes(size, 60);
        assert_eq!(buf, want, "the descriptor carries exactly the ramp");
    }

    /// S4: an unusable `gamma_size` (0 or above the bounded cap) is a
    /// failure, never a fake success; the gesture finishes silently and the
    /// next gesture retries acquisition.
    #[test]
    fn invalid_gamma_size_fails_the_gesture_and_allows_retry() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Sizing]);
        g.target(50.0, t.at(0));
        // Size 0 cannot hold a ramp: the control is dead and failed.
        assert_eq!(g.sized(0, 0, t.at(1)), Step::Idle);
        assert_eq!(
            g.target(60.0, t.at(2)),
            Step::Idle,
            "failed gesture never re-acquires mid-gesture"
        );
        assert_eq!(
            g.commit(60.0, t.at(3)),
            Step::Idle,
            "no fake successful state"
        );
        // The next gesture retries acquisition (the rig re-plans and the
        // refused output arrives as a fresh Sizing control).
        g.mark_acquired(vec![RampState::Sizing]);
        // An oversized ramp request is bounded the same way.
        g.mark_acquired(vec![RampState::Sizing]);
        assert_eq!(g.sized(0, MAX_GAMMA_SIZE + 1, t.at(4)), Step::Idle);
        g.mark_acquired(vec![RampState::Sizing]);
    }

    /// S4: `finished`/`failed` (e.g. gammastep holding the output) kill the
    /// gesture's writes and the next gesture starts a clean acquisition.
    #[test]
    fn dead_control_fails_the_gesture_and_allows_retry() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Ready(256)]);
        assert_eq!(g.target(50.0, t.at(0)), Step::Apply(50.0));
        // The compositor transfers control elsewhere mid-session.
        assert_eq!(g.dead(0), Step::Idle);
        assert_eq!(
            g.target(70.0, t.at(20)),
            Step::Idle,
            "no writes after the control died"
        );
        assert_eq!(g.commit(70.0, t.at(30)), Step::Idle);
        g.mark_acquired(vec![RampState::Sizing]);
    }

    /// S4: acquisition happens lazily — the first user change, never at
    /// startup — and a same-value write stays silent.
    #[test]
    fn acquisition_is_lazy_and_duplicate_targets_are_silent() {
        let t = T0;
        let mut g = GammaState::new();
        // No gesture yet: nothing acquired, nothing pending.
        assert!(!g.pending());
        // First user change: acquire now.
        assert_eq!(g.target(80.0, t.at(0)), Step::Acquire);
        assert!(g.pending(), "the value awaits the (not yet sized) controls");
        // Acquisition completes with real sizes; the pending value applies
        // on the pace deadline.
        g.mark_acquired(vec![RampState::Ready(64)]);
        assert_eq!(g.pace_tick(t.at(16)), Step::Apply(80.0));
        // Repeating the applied value is silent — no write, no pending.
        assert_eq!(g.target(80.0, t.at(32)), Step::Idle);
        assert!(
            !g.pending(),
            "a duplicate target must not arm the pace timer"
        );
    }

    /// T1 S4 spot-check: a control that fails must not silence the
    /// surviving outputs — the dead output is skipped, the good ones keep
    /// receiving the live value, and only losing the LAST usable control
    /// fails the gesture outright.
    #[test]
    fn one_failed_output_does_not_suppress_the_good_ones() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Ready(256), RampState::Ready(256)]);
        assert_eq!(g.target(50.0, t.at(0)), Step::Apply(50.0));
        // The first output dies (compositor refusal); the second stays usable.
        assert_eq!(g.dead(0), Step::Idle);
        assert!(!g.is_failed(), "a survivor keeps the gesture alive");
        assert_eq!(
            g.target(70.0, t.at(20)),
            Step::Apply(70.0),
            "the good output is still driven"
        );
        // Release of the already-applied value stays a no-op.
        assert_eq!(
            g.commit(70.0, t.at(30)),
            Step::Idle,
            "no duplicate on the survivor"
        );
        assert_eq!(g.target(80.0, t.at(50)), Step::Apply(80.0));
        // Losing the LAST usable control fails the gesture for real.
        assert_eq!(g.dead(1), Step::Idle);
        assert!(g.is_failed());
        assert_eq!(g.target(90.0, t.at(60)), Step::Idle);
        g.mark_acquired(vec![RampState::Sizing, RampState::Sizing]);
    }

    /// T1 S4 spot-check: a control whose gamma_size answers late must still
    /// receive the CURRENT applied level, even when the pending value was
    /// already flushed by an earlier-sized control.
    #[test]
    fn late_sized_control_receives_the_current_applied_level() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Sizing, RampState::Sizing]);
        g.target(50.0, t.at(0)); // retained: nothing ready yet
        assert_eq!(
            g.sized(0, 256, t.at(10)),
            Step::Apply(50.0),
            "first sizing flushes the pending value"
        );
        assert!(!g.pending(), "the flush cleared pending");
        assert_eq!(
            g.sized(1, 128, t.at(20)),
            Step::Apply(50.0),
            "the late control gets the CURRENT applied level, not the native ramp"
        );
    }

    /// R3: reconciliation recovers refused, missing and stale outputs
    /// while healthy mappings and the applied level survive untouched.
    #[test]
    fn reconciliation_recovers_dead_missing_and_stale_outputs() {
        let t = T0;
        let mut g = GammaState::new();
        // Two outputs: one dims live, the other is refused (e.g. gammastep).
        g.mark_acquired(vec![RampState::Ready(256), RampState::Sizing]);
        g.target(50.0, t.at(0));
        assert_eq!(g.sized(0, 256, t.at(10)), Step::Apply(50.0), "healthy output dims live");
        assert_eq!(g.dead(1), Step::Idle);
        assert!(!g.is_failed(), "the survivor keeps the gesture alive");
        // NEXT GESTURE: retry the refused output; keep health and level.
        g.mark_acquired(vec![RampState::Ready(256), RampState::Sizing]);
        assert_eq!(g.controls[0], RampState::Ready(256));
        assert_eq!(g.sized(1, 128, t.at(30)), Step::Apply(50.0));
        g.mark_acquired(vec![RampState::Ready(256), RampState::Ready(128), RampState::Sizing]);
        assert_eq!(g.sized(2, 512, t.at(50)), Step::Apply(50.0));
        // The middle output disconnects: drop its stale control.
        g.mark_acquired(vec![RampState::Ready(256), RampState::Sizing]);
        assert_eq!(g.controls[0], RampState::Ready(256), "stale control dropped, survivors kept");
        assert!(!g.pending());
    }

    /// Ramp degenerate sizes: 0 is empty; 1 avoids the (size-1) divide.
    #[test]
    fn ramp_handles_degenerate_sizes_without_dividing_by_zero() {
        assert_eq!(ramp_bytes(0, 100).len(), 0);
        let one = ramp_bytes(1, 40);
        let v = u16::from_le_bytes([one[0], one[1]]);
        assert_eq!(
            v,
            (65535u32 * 40 / 100) as u16,
            "one entry = scaled maximum"
        );
    }

    /// The pace timer only tracks a pending value sitting on a READY
    /// control; while waiting solely on gamma_size it must report no work
    /// so the shell's timer drops instead of spinning.
    #[test]
    fn pace_timer_only_tracks_ready_controls() {
        let t = T0;
        let mut g = GammaState::new();
        g.mark_acquired(vec![RampState::Sizing]);
        g.target(50.0, t.at(0));
        assert!(
            !g.pace_relevant(),
            "waiting only on gamma_size: no timer work"
        );
        assert!(g.pending(), "the value is still retained for sizing");
        g.mark_acquired(vec![RampState::Ready(64)]);
        assert_eq!(g.target(60.0, t.at(10)), Step::Apply(60.0));
        assert_eq!(
            g.target(65.0, t.at(12)),
            Step::Idle,
            "stashed inside the pace window"
        );
        assert!(
            g.pace_relevant(),
            "a pending value on a ready control is paced"
        );
        assert_eq!(
            g.pace_tick(t.at(25)),
            Step::Idle,
            "not yet due (16ms after the t10 apply)"
        );
        assert_eq!(g.pace_tick(t.at(26)), Step::Apply(65.0));
        assert!(!g.pace_relevant(), "flushed: no timer work left");
    }
}

/// Wire-level end-to-end proof of the rig; see `mock_wayland.rs`.
#[cfg(test)]
mod mock_wayland;
