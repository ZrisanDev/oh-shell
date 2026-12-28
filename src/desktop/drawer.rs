//! F15 T5: the framed desktop's drawer interactions — pure, per-output
//! drawer state with the configured motion timings.
//!
//! This is the state machine behind the reference `main.rs` drawer layer,
//! lifted out of the reactive runtime into an ordinary struct the Wayland
//! side (later slice) drives. One [`DrawerState`] per output; nothing here
//! touches surfaces, channels or clocks, so every rule is testable with
//! plain [`Duration`]s.
//!
//! Contract (matching the pinned caelestia-ink `main.rs`):
//!
//! - **Peeked drawers (hot edges).** `edge_enter` opens a drawer as a
//!   *peek* — the reference's `peek()` + `hot_edge()`: the drawer opens,
//!   the peek is remembered, and closing is delayed, not immediate. The
//!   pointer resting on the edge does nothing further, so the peek stays;
//!   `edge_leave` (without drawer hover) arms the configured `leave_ms`
//!   grace; re-entering the drawer (`set_hover(true)`) cancels it;
//!   leaving the drawer re-arms it. The armed deadline expiring closes
//!   the peek — the reference's `cx.after(LEAVE, ...)` closure, including
//!   its re-check that this menu is still the peeked one.
//! - **Modal drawers.** A drawer opened directly (`open_direct`/`toggle`,
//!   the reference's bar/key/IPC path) is *modal* — `close_all` first
//!   (`only()`), the peek is cleared, and hot edges refuse to open
//!   anything (`s.modal()`) until it closes. A peeked drawer is not
//!   modal: it lets clicks through around it.
//! - **Mutually exclusive targets.** Every direct open runs
//!   `close_all`-then-set (the reference's `only()`), and opening a peek
//!   while another drawer is peeked closes the other first.
//! - **Configured, reversible motion.** Every open/close animates the
//!   drawer's depth from its *current* progress toward the target over
//!   `open_ms`/`close_ms` (the reference's `toward()`: `cx.animate` with
//!   `OPEN`/`CLOSE`), so a target flipped mid-flight reverses from where
//!   it is at the new target's speed. Progress is linear; the visual
//!   easing stays a rendering concern.
//! - **Idle means no wakeups.** The model owns no timers; it reports the
//!   single next instant it must be driven (`next_wakeup`). A fresh or
//!   fully settled state returns `None` — the integration arms nothing,
//!   exactly like the reference's `drawers` memo letting the frame go
//!   quiet once every progress value has landed.
//! - **`any_active`** mirrors that same `drawers` memo (any progress
//!   `> 0.001`): the GPU-drawing window the later slice uses.
//!
//! Wayland wiring (edge gesture surfaces, the animation timer, per-output
//! ownership in the shell loop) lands in the next slice; this module only
//! decides what the state *means*.

use std::time::Duration;

use crate::desktop::MotionConfig;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A drawer a hot edge can peek or a direct request can open (the
/// reference's `Menu`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drawer {
    Dashboard,
    Launcher,
    Session,
    Notifications,
}

impl Drawer {
    /// Every drawer, in reference `Menu` order.
    pub const ALL: [Drawer; 4] = [
        Drawer::Dashboard,
        Drawer::Launcher,
        Drawer::Session,
        Drawer::Notifications,
    ];

    /// Index into the per-drawer state arrays.
    pub fn index(self) -> usize {
        match self {
            Drawer::Dashboard => 0,
            Drawer::Launcher => 1,
            Drawer::Session => 2,
            Drawer::Notifications => 3,
        }
    }
}

/// One in-flight depth animation: from `from` toward `to`, starting at
/// `start`, taking `duration`. Progress is linear; the leg is replaced,
/// never resumed, when the target flips (reversibility comes from
/// restarting at the current depth).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leg {
    from: f32,
    to: f32,
    start: Duration,
    duration: Duration,
}

/// One armed peek-close grace deadline (the reference's leave timer).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leave {
    drawer: Drawer,
    at: Duration,
}

/// Per-output drawer state: which drawers are open, how far each has
/// animated, which one is peeked, where the pointer hovers, and the
/// pending peek-close deadline.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawerState {
    motion: MotionConfig,
    open: [bool; Drawer::ALL.len()],
    progress: [f32; Drawer::ALL.len()],
    hovered: [bool; Drawer::ALL.len()],
    peek: Option<Drawer>,
    leave: Option<Leave>,
    legs: [Option<Leg>; Drawer::ALL.len()],
}

impl DrawerState {
    /// Smallest depth the reference treats as "showing" (`> 0.001` in
    /// the `drawers` memo). A retarget that would not cross it is a
    /// no-op instead of a leg, so degenerate flips arm no wakeups.
    const EPSILON: f32 = 1e-3;

    /// A fresh, idle, all-closed state for one output.
    pub fn new(motion: MotionConfig) -> Self {
        Self {
            motion,
            open: [false; 4],
            progress: [0.0; 4],
            hovered: [false; 4],
            peek: None,
            leave: None,
            legs: [None; 4],
        }
    }

    // -- Queries ---------------------------------------------------------

    /// Whether the drawer's target is open (regardless of animation).
    pub fn is_open(&self, drawer: Drawer) -> bool {
        self.open[drawer.index()]
    }

    /// The drawer's animated depth in `0.0..=1.0`.
    pub fn progress(&self, drawer: Drawer) -> f32 {
        self.progress[drawer.index()]
    }

    /// The drawer a hot edge peeked, if any (the reference's `peek`).
    pub fn peeked(&self) -> Option<Drawer> {
        self.peek
    }

    /// Whether the pointer is over the drawer's contents.
    pub fn hovered(&self, drawer: Drawer) -> bool {
        self.hovered[drawer.index()]
    }

    /// The reference's `modal()`: some drawer was opened directly (no
    /// peek owns it), so hot edges must not open anything and the shell
    /// takes the keyboard.
    pub fn is_modal(&self) -> bool {
        self.peek.is_none() && self.open.iter().any(|open| *open)
    }

    /// The reference's `drawers` memo: any progress `> 0.001` means a
    /// drawer is (still) showing.
    pub fn any_active(&self) -> bool {
        self.progress.iter().any(|depth| *depth > Self::EPSILON)
    }

    /// The next instant the state must be driven again: the earliest
    /// animation-frame deadline or armed peek-close deadline. `None`
    /// means settled — driving this state would be a wasted wakeup.
    pub fn next_wakeup(&self) -> Option<Duration> {
        let mut earliest: Option<Duration> = None;
        let mut consider = |at: Duration| {
            if earliest.is_none_or(|current| at < current) {
                earliest = Some(at);
            }
        };
        for leg in self.legs.iter().flatten() {
            consider(leg.start + leg.duration);
        }
        if let Some(leave) = self.leave {
            consider(leave.at);
        }
        earliest
    }

    // -- Events ----------------------------------------------------------

    /// A hot edge was entered (the reference's `peek().0`): opens `drawer`
    /// as a peek unless a modal drawer holds the screen. Opening one peek
    /// closes another; a resting pointer arms nothing.
    pub fn edge_enter(&mut self, drawer: Drawer, now: Duration) {
        if self.is_modal() {
            return;
        }
        // `only()`: everything closes first, then this drawer opens as
        // the one peeked drawer; the grace timer stays stopped while the
        // pointer rests on the edge.
        self.close_all(now);
        self.set_target(drawer, true, now);
        self.peek = Some(drawer);
    }

    /// A hot edge was left (the reference's `peek().1`): arms the
    /// `leave_ms` grace unless the pointer already reached the drawer or
    /// this menu is not the peeked one.
    pub fn edge_leave(&mut self, drawer: Drawer, now: Duration) {
        if self.peek == Some(drawer) && !self.hovered[drawer.index()] {
            self.arm_leave(drawer, now);
        }
    }

    /// The pointer entered or left the drawer's contents (the reference's
    /// `hovered` effect): entering cancels the pending grace, leaving a
    /// still-peeked drawer re-arms it.
    pub fn set_hover(&mut self, drawer: Drawer, hovering: bool, now: Duration) {
        let index = drawer.index();
        self.hovered[index] = hovering;
        if hovering {
            // `leave.stop()` — unconditional, like the reference effect;
            // a non-peeked drawer never armed a deadline anyway.
            self.leave = None;
        } else if self.peek == Some(drawer) {
            self.arm_leave(drawer, now);
        }
    }

    /// Fires every grace deadline that has come due (the reference's
    /// `cx.after(LEAVE, ...)` closure): the peeked drawer closes, the
    /// peek clears. Earlier calls are no-ops.
    pub fn expire_due_leave(&mut self, now: Duration) {
        let due = matches!(self.leave, Some(leave) if leave.at <= now);
        if due {
            let drawer = self.leave.map(|leave| leave.drawer);
            self.leave = None;
            if let Some(drawer) = drawer {
                // The closure's re-check: only the still-peeked menu
                // closes (a drawer unpeeked meanwhile already cleared
                // this deadline with `close_all`).
                if self.peek == Some(drawer) {
                    self.peek = None;
                    self.set_target(drawer, false, now);
                }
            }
        }
    }

    /// A direct toggle request (the reference's IPC `toggle`):
    /// `close_all`, then flip this drawer.
    pub fn toggle(&mut self, drawer: Drawer, now: Duration) {
        let open = !self.open[drawer.index()];
        self.only(drawer, open, now);
    }

    /// A direct open request (the reference's IPC `open` / `tab` /
    /// `search`): `close_all`, then open this drawer.
    pub fn open_direct(&mut self, drawer: Drawer, now: Duration) {
        self.only(drawer, true, now);
    }

    /// A direct close request (the reference's IPC `close`): closes only
    /// this target; other drawers and an armed peek stay as they are.
    pub fn close_direct(&mut self, drawer: Drawer, now: Duration) {
        self.set_target(drawer, false, now);
    }

    /// Advances every in-flight animation to `now`. Progress clamps at
    /// its target and the leg retires; grace deadlines are NOT fired
    /// here — drive [`Self::expire_due_leave`] for those.
    pub fn tick(&mut self, now: Duration) {
        for (index, slot) in self.legs.iter_mut().enumerate() {
            if let Some(leg) = *slot {
                let elapsed = now.saturating_sub(leg.start);
                if elapsed >= leg.duration {
                    self.progress[index] = leg.to;
                    *slot = None;
                } else {
                    let fraction = elapsed.as_secs_f32() / leg.duration.as_secs_f32();
                    self.progress[index] = leg.from + (leg.to - leg.from) * fraction;
                }
            }
        }
    }

    // -- Internals (the reference's private helpers) ----------------------

    /// The reference's `only()`: `close_all`, then set this one target.
    fn only(&mut self, drawer: Drawer, open: bool, now: Duration) {
        self.close_all(now);
        self.set_target(drawer, open, now);
    }

    /// The reference's `close_all`: every drawer closes (including an
    /// open peek and its armed grace); hover memory stays, as upstream.
    /// The closing legs start at `now` — the event's instant — so an
    /// interrupted drawer reverses from its live depth.
    fn close_all(&mut self, now: Duration) {
        for drawer in Drawer::ALL {
            if self.open[drawer.index()] {
                self.set_target(drawer, false, now);
            }
        }
        self.peek = None;
        self.leave = None;
    }

    /// Arms one `leave_ms` grace deadline. Re-arming restarts the full
    /// delay, like the reference timer's `restart()`.
    fn arm_leave(&mut self, drawer: Drawer, now: Duration) {
        self.leave = Some(Leave { drawer, at: now + Duration::from_millis(self.motion.leave_ms as u64) });
    }

    /// Retargets one drawer's depth. A flip mid-flight starts a fresh
    /// leg from the CURRENT depth over the new target's duration (the
    /// reference's `toward()` re-animating from the live value), so
    /// reversals take the reversal's pace. A retarget that would not
    /// move the depth across the epsilon (a degenerate flip, a settled
    /// target re-asserted) is a snap, not a leg — it arms no wakeup.
    fn set_target(&mut self, drawer: Drawer, open: bool, now: Duration) {
        let index = drawer.index();
        self.open[index] = open;
        let to = if open { 1.0 } else { 0.0 };
        let from = self.progress[index];
        if (to - from).abs() <= Self::EPSILON {
            self.progress[index] = to;
            self.legs[index] = None;
            return;
        }
        let ms = if open { self.motion.open_ms } else { self.motion.close_ms } as u64;
        self.legs[index] = Some(Leg { from, to, start: now, duration: Duration::from_millis(ms) });
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference Ink motion: open 420 ms, close 240 ms, leave 220 ms.
    fn ink() -> MotionConfig {
        MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 }
    }

    fn state() -> DrawerState {
        DrawerState::new(ink())
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn close_to(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "progress {actual} != {expected}"
        );
    }

    #[test]
    fn a_fresh_state_starts_idle_and_closed() {
        let s = state();
        for drawer in Drawer::ALL {
            assert!(!s.is_open(drawer));
            close_to(s.progress(drawer), 0.0);
            assert!(!s.hovered(drawer));
        }
        assert_eq!(s.peeked(), None);
        assert!(!s.is_modal());
        assert!(!s.any_active());
        assert_eq!(s.next_wakeup(), None, "idle state must not wake up");
    }

    #[test]
    fn progress_follows_the_configured_open_and_close_durations() {
        let mut s = state();
        s.edge_enter(Drawer::Dashboard, ms(0));
        assert_eq!(s.peeked(), Some(Drawer::Dashboard));
        s.tick(ms(210));
        close_to(s.progress(Drawer::Dashboard), 0.5);
        s.tick(ms(420));
        close_to(s.progress(Drawer::Dashboard), 1.0);
        assert!(!s.is_modal(), "a peeked drawer is not modal");
        // Close runs at the (shorter) close pace.
        s.close_direct(Drawer::Dashboard, ms(420));
        s.tick(ms(540));
        close_to(s.progress(Drawer::Dashboard), 0.5);
        s.tick(ms(660));
        close_to(s.progress(Drawer::Dashboard), 0.0);
    }

    #[test]
    fn reversing_mid_flight_continues_from_the_current_progress() {
        let mut s = state();
        s.edge_enter(Drawer::Launcher, ms(0));
        s.tick(ms(105)); // a quarter open
        close_to(s.progress(Drawer::Launcher), 0.25);
        s.toggle(Drawer::Launcher, ms(105)); // reverse now
        // The remaining 0.25 closes over the full close duration.
        s.tick(ms(105 + 240));
        close_to(s.progress(Drawer::Launcher), 0.0);
        // The old open leg is gone: more time changes nothing.
        s.tick(ms(10_000));
        close_to(s.progress(Drawer::Launcher), 0.0);
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn leaving_the_edge_closes_the_peek_after_the_configured_leave_delay() {
        let mut s = state();
        s.edge_enter(Drawer::Session, ms(0));
        s.tick(ms(1_000));
        assert!(s.is_open(Drawer::Session));
        s.edge_leave(Drawer::Session, ms(1_000));
        assert_eq!(s.next_wakeup(), Some(ms(1_220)), "armed grace deadline");
        s.tick(ms(1_219));
        s.expire_due_leave(ms(1_219));
        assert!(s.is_open(Drawer::Session), "one millisecond early");
        s.expire_due_leave(ms(1_220));
        assert!(!s.is_open(Drawer::Session));
        assert_eq!(s.peeked(), None);
        // The close animates over close_ms from full depth.
        s.tick(ms(1_220 + 240));
        close_to(s.progress(Drawer::Session), 0.0);
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn reentering_the_drawer_before_the_deadline_cancels_the_close() {
        let mut s = state();
        s.edge_enter(Drawer::Notifications, ms(0));
        s.tick(ms(1_000)); // settle the open first
        s.edge_leave(Drawer::Notifications, ms(1_000));
        s.set_hover(Drawer::Notifications, true, ms(1_100));
        assert_eq!(s.next_wakeup(), None, "hover cancelled the grace");
        s.tick(ms(5_000));
        s.expire_due_leave(ms(5_000));
        assert!(s.is_open(Drawer::Notifications));
        assert_eq!(s.peeked(), Some(Drawer::Notifications));
    }

    #[test]
    fn unhovering_a_peeked_drawer_rearms_the_leave_delay() {
        let mut s = state();
        s.edge_enter(Drawer::Session, ms(0));
        s.tick(ms(1_000)); // settle the open first
        s.set_hover(Drawer::Session, true, ms(1_000));
        s.set_hover(Drawer::Session, false, ms(1_010));
        assert_eq!(s.next_wakeup(), Some(ms(1_010 + 220)));
    }

    #[test]
    fn a_pointer_resting_on_the_edge_keeps_the_peek_open() {
        let mut s = state();
        s.edge_enter(Drawer::Dashboard, ms(0));
        s.tick(ms(1_000)); // fully open, pointer still on the edge
        assert_eq!(s.next_wakeup(), None, "settled peek arms nothing");
        s.expire_due_leave(ms(1_000));
        assert!(s.is_open(Drawer::Dashboard));
    }

    #[test]
    fn a_hot_edge_never_opens_while_a_direct_drawer_is_modal() {
        let mut s = state();
        s.open_direct(Drawer::Dashboard, ms(0));
        assert!(s.is_modal());
        s.edge_enter(Drawer::Launcher, ms(1));
        assert!(!s.is_open(Drawer::Launcher), "modal blocks the edge");
        assert_eq!(s.peeked(), None);
    }

    #[test]
    fn opening_one_peek_closes_the_other() {
        let mut s = state();
        s.edge_enter(Drawer::Dashboard, ms(0));
        s.tick(ms(1_000));
        s.edge_enter(Drawer::Launcher, ms(1_000));
        assert!(!s.is_open(Drawer::Dashboard), "other peek closed");
        assert_eq!(s.peeked(), Some(Drawer::Launcher));
        assert!(s.is_open(Drawer::Launcher));
    }

    #[test]
    fn toggle_is_exclusive_and_clears_the_peek() {
        let mut s = state();
        s.edge_enter(Drawer::Dashboard, ms(0));
        s.tick(ms(1_000));
        s.toggle(Drawer::Launcher, ms(1_000));
        assert!(!s.is_open(Drawer::Dashboard));
        assert_eq!(s.peeked(), None, "direct open clears the peek");
        assert!(s.is_open(Drawer::Launcher));
        assert!(s.is_modal());
        // Toggling again closes it and the state goes idle.
        s.tick(ms(1_000 + 420));
        s.toggle(Drawer::Launcher, ms(1_420));
        assert!(!s.is_open(Drawer::Launcher));
        s.tick(ms(1_420 + 240));
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn direct_close_closes_only_its_own_target() {
        let mut s = state();
        s.open_direct(Drawer::Dashboard, ms(0));
        s.close_direct(Drawer::Launcher, ms(1));
        assert!(s.is_open(Drawer::Dashboard), "unrelated target kept");
        assert!(s.is_modal());
        s.close_direct(Drawer::Dashboard, ms(2));
        assert!(!s.is_open(Drawer::Dashboard));
    }

    #[test]
    fn idle_state_never_reports_a_wakeup_across_a_full_cycle() {
        let mut s = state();
        s.open_direct(Drawer::Session, ms(0));
        assert_eq!(s.next_wakeup(), Some(ms(420)));
        s.tick(ms(420));
        assert_eq!(s.next_wakeup(), None, "open settled");
        s.toggle(Drawer::Session, ms(420));
        s.tick(ms(420 + 240));
        assert_eq!(s.next_wakeup(), None, "closed and settled");
    }

    #[test]
    fn leave_expiry_respects_its_deadline_and_owner() {
        let mut s = state();
        // Nothing armed: expiring is a no-op.
        s.expire_due_leave(ms(100));
        s.edge_enter(Drawer::Launcher, ms(0));
        s.edge_leave(Drawer::Launcher, ms(1_000));
        // Another drawer's name in the call cannot fire early either way:
        // the model only holds the armed deadline.
        s.expire_due_leave(ms(1_100));
        assert_eq!(s.peeked(), Some(Drawer::Launcher), "deadline not due");
        s.expire_due_leave(ms(1_220));
        assert_eq!(s.peeked(), None);
    }

    #[test]
    fn any_active_matches_the_reference_drawers_threshold() {
        let mut s = state();
        // Opened and closed in the same instant: the close retargets
        // from depth 0.0, a degenerate leg that snaps and arms nothing,
        // so depth never left the invisible band and nothing shows.
        s.open_direct(Drawer::Dashboard, ms(0));
        s.close_direct(Drawer::Dashboard, ms(0));
        assert!(!s.any_active());
        assert_eq!(s.next_wakeup(), None, "degenerate legs arm nothing");
        s.edge_enter(Drawer::Dashboard, ms(0));
        s.tick(ms(210));
        assert!(s.any_active(), "half open shows");
        s.tick(ms(420));
        assert!(s.any_active(), "fully open shows");
        s.close_direct(Drawer::Dashboard, ms(420));
        s.tick(ms(420 + 240));
        assert!(!s.any_active());
    }
}
