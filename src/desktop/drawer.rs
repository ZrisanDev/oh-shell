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

use crate::desktop::frame;
use crate::desktop::popout::{Popout, PopoutState};
use crate::desktop::toasts::ToastState;
use crate::desktop::{DesktopConfig, MotionConfig};
/// The controls drawer's width beside the bar — the render page's own
/// pinned `control::BODY`, imported verbatim so the geometry and the
/// pixels can never disagree about the drawer's size.
use crate::render::controls::BODY as CONTROLS_WIDTH;
/// The OSD panel's `(depth, height)` — the render page's own pinned
/// `osd::OSD_PAGE` (reference tokens: sliderWidth 30, sliderHeight 150,
/// spacing.medium 12, padding.large 16), same verbatim rule.
use crate::render::controls::OSD_PAGE as OSD_SIZE;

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
    /// The control center beside the bar (reference `control.rs`): the
    /// level rows the status pill opens — no hot edge of its own, the
    /// rail carries that edge.
    Controls,
    /// The right-edge OSD panel (F16 S7, reference `modules/osd`): two
    /// vertical filled sliders — volume and brightness — peeking from
    /// the right edge. No direct opener: it peeks from its hot edge and
    /// announces itself on device changes (the reference Wrapper's
    /// `show()`); the session drawer owns the rail's power button.
    Osd,
}

impl Drawer {
    /// Every drawer, in reference `Menu` order, the bar-side controls
    /// appended, and F16's OSD panel last.
    pub const ALL: [Drawer; 6] = [
        Drawer::Dashboard,
        Drawer::Launcher,
        Drawer::Session,
        Drawer::Notifications,
        Drawer::Controls,
        Drawer::Osd,
    ];

    /// Index into the per-drawer state arrays.
    pub fn index(self) -> usize {
        match self {
            Drawer::Dashboard => 0,
            Drawer::Launcher => 1,
            Drawer::Session => 2,
            Drawer::Notifications => 3,
            Drawer::Controls => 4,
            Drawer::Osd => 5,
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

/// The keyboard focus a frame's strips assert (F16 T4, S5): the strips'
/// `KeyboardInteractivity::None` reservation holds everywhere — except the
/// bottom strip while the launcher drawer's TARGET is open, which takes
/// the keyboard so typing works without an extra click (niri grants a
/// layer surface with exclusive interactivity the focus while it maps).
/// Every close path clears the target, so the grab releases the moment
/// the drawer closes — a stuck grab would lock the user out of their
/// apps, the critical requirement this decision exists for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboardGrab {
    /// No strip takes the keyboard (the F15 reservation).
    #[default]
    Free,
    /// The bottom strip takes the keyboard while the launcher is open.
    Launcher,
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
    /// F16 T3 (S1): the rail popouts' own state — the drawers' smaller
    /// sibling on the left edge. A modal drawer suppresses it, and every
    /// `close_all` closes it with the rest, so the popout and the other
    /// drawers never fight over an edge.
    popout: PopoutState,
    /// F17 T14 (S19): the corner's toast presence — the popup stack's
    /// eased box. Not a drawer: no hot edge, no peek, never closed by
    /// `close_all` (toasts are transient; the notifications drawer
    /// simply covers the corner while it shows). The model rows drive
    /// presence at the draw, never an event path.
    toasts: ToastState,
    /// F16 T4 (S5): the launcher's engagement bit — the user typed or
    /// key-selected since the drawer opened. While it holds, the peeked
    /// launcher NEVER arms its leave grace: moving the pointer away does
    /// not close a drawer someone is typing into (Escape, launching, a
    /// click outside or toggling the logo do). Cleared whenever the
    /// launcher's target closes, so it can never outlive the grab.
    engaged: bool,
}

impl DrawerState {
    /// Smallest depth the reference treats as "showing" (`> 0.001` in
    /// the `drawers` memo). A retarget that would not cross it is a
    /// no-op instead of a leg, so degenerate flips arm no wakeups.
    const EPSILON: f32 = 1e-3;

    /// A fresh, idle, all-closed state for one output.
    pub fn new(motion: MotionConfig) -> Self {
        Self {
            motion: motion.clone(),
            open: [false; Drawer::ALL.len()],
            progress: [0.0; Drawer::ALL.len()],
            hovered: [false; Drawer::ALL.len()],
            peek: None,
            leave: None,
            legs: [None; Drawer::ALL.len()],
            popout: PopoutState::new(motion.clone()),
            toasts: ToastState::new(motion.clone()),
            engaged: false,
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

    /// F16 T3: the rail popouts' state (queries: current popout, box
    /// hover, eased depth, center).
    pub fn popout(&self) -> &PopoutState {
        &self.popout
    }

    /// F17 T14: the corner's toast presence (queries: eased fraction,
    /// showing, extent).
    pub fn toasts(&self) -> &ToastState {
        &self.toasts
    }

    /// F17 T14: the toast presence's mutable half — the frame's draw
    /// drives presence and extent from the model rows.
    pub fn toasts_mut(&mut self) -> &mut ToastState {
        &mut self.toasts
    }

    /// F16 T3: the pointer moved onto a rail item whose popout is
    /// `popout` (centered on the item's output-space `center` y). A
    /// modal drawer refuses — the popout never opens over one — and the
    /// refusal is reported (`false`) so the caller's routing memory can
    /// forget the hit and re-decide once the modal closes.
    pub fn focus_popout(&mut self, popout: Popout, center: f32, now: Duration) -> bool {
        if self.is_modal() {
            return false;
        }
        self.popout.focus(popout, center, now);
        true
    }

    /// F16 T3/F16 S9: marks the popout's current page renderable (a tray
    /// menu's layout arrived) or not (its fetch started). A not-ready box
    /// is suppressed, never an empty paper rectangle.
    pub fn set_popout_ready(&mut self, ready: bool, now: Duration) {
        self.popout.set_ready(ready, now);
    }

    /// F17 T11 S14: records the tray-menu identity that just answered
    /// EMPTY (the rail decision routes that item's tip from now on).
    pub fn note_tray_menu_empty(&mut self, service: &str, path: &str) {
        self.popout.note_tray_menu_empty(service, path);
    }

    /// F16 S9: the current page's measured height, morphed by the box.
    pub fn set_popout_extent(&mut self, height: f32, now: Duration) {
        self.popout.set_extent(height, now);
    }

    /// F16 T3: the pointer is back on the current popout's rail item —
    /// an armed grace cancels, the center refreshes. S9: `keep` now
    /// re-opens a closed or closing popout, so it refuses under a
    /// modal drawer exactly like [`Self::focus_popout`] does — the
    /// box never lifts back over an open drawer.
    pub fn keep_popout(&mut self, center: f32, now: Duration) {
        if self.is_modal() {
            return;
        }
        self.popout.keep(center, now);
    }

    /// F16 T3: the pointer moved onto the rail with no popout under it.
    pub fn blank_popout_rail(&mut self, now: Duration) {
        self.popout.blank_rail(now);
    }

    /// F16 T3: the pointer entered or left the popout box.
    pub fn popout_hover(&mut self, hovering: bool, now: Duration) {
        self.popout.set_hover(hovering, now);
    }

    /// F18 T2 (S4): the popout pin (the Wi-Fi password entry's
    /// keyboard rule — the panel stays while the user types).
    pub fn set_popout_pinned(&mut self, pinned: bool) {
        self.popout.set_pinned(pinned);
    }

    /// F16 T3: a direct close (a triggered menu item's own rule — the
    /// reference TrayMenu closes after `triggered()`).
    pub fn close_popout(&mut self, now: Duration) {
        self.popout.close(now);
    }

    /// F16 S10: drops the popout at once (an empty or vanished tray
    /// menu) so no late answer can bring it back.
    pub fn dismiss_popout(&mut self) {
        self.popout.dismiss();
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

    /// F16 T4 (S5): the keyboard grab the strips assert right now — the
    /// launcher drawer's target open, no other drawer ever (the F15
    /// `KeyboardInteractivity::None` reservation elsewhere).
    #[allow(dead_code)] // the model's query surface, pinned by the drawer tests
    pub fn keyboard_grab(&self) -> KeyboardGrab {
        if self.open[Drawer::Launcher.index()] {
            KeyboardGrab::Launcher
        } else {
            KeyboardGrab::Free
        }
    }

    /// F16 T4 (S5): the typed launcher's engagement bit (see the field's
    /// docs). The wiring mirrors the input model's touches into this.
    /// Engaging cancels an already armed leave deadline: the user is
    /// typing into the drawer, so a pointer-away grace armed before the
    /// first keystroke must not close it under the query (the reference's
    /// `leave.stop()` on interaction).
    pub fn set_engaged(&mut self, engaged: bool) {
        self.engaged = engaged;
        if engaged {
            self.leave = None;
        }
    }

    /// F16 T4 (S5): whether the launcher drawer is engaged.
    #[allow(dead_code)] // the model's query surface — pinned by tests
    pub fn engaged(&self) -> bool {
        self.engaged
    }

    /// The reference's `drawers` memo: any progress `> 0.001` means a
    /// drawer is (still) showing.
    pub fn any_active(&self) -> bool {
        self.progress.iter().any(|depth| *depth > Self::EPSILON)
    }

    /// The drawer's depth as the reference renders it: the active leg's
    /// timeline run through the pinned OPEN/CLOSE curve — the reference's
    /// `cx.animate` interpolating `from + (to - from) * curve(q)` — with
    /// settled targets exact. The linear time fraction of the leg is
    /// recovered from the stored progress; no clock is owned.
    pub fn eased_depth(&self, drawer: Drawer) -> f32 {
        let index = drawer.index();
        match self.legs[index] {
            Some(leg) if leg.to != leg.from => {
                let q = ((self.progress[index] - leg.from) / (leg.to - leg.from)).clamp(0.0, 1.0);
                let curve = if leg.to > leg.from { OPEN_BEZIER } else { CLOSE_BEZIER };
                leg.from + (leg.to - leg.from) * bezier_at(q, curve)
            }
            _ => self.progress[index],
        }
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
        // F16 T3: the popout's legs and grace ride the same schedule.
        if let Some(at) = self.popout.next_wakeup() {
            consider(at);
        }
        // F17 T14: the toast presence and its extent morph ride it too.
        if let Some(at) = self.toasts.next_wakeup() {
            consider(at);
        }
        earliest
    }

    /// Whether an open/close leg is in flight (drawers and the popout
    /// alike). The shell's pace timer
    /// renders at its bounded cadence only while this is true; a settled
    /// state — an armed grace included — waits for its exact deadline.
    pub fn is_animating(&self) -> bool {
        self.legs.iter().any(|leg| leg.is_some())
            || self.popout_leg_in_flight()
            || self.toasts.is_animating()
    }

    /// A clone of this state with every animation snapped to its target
    /// and the legs retired (S27): the frame computes the SETTLED extents
    /// at the instant a leg arms, so the strip surfaces size once at arm
    /// and once at settle instead of resizing (a configure round-trip, a
    /// fresh shm pool and a new placement) on every animation frame.
    /// Pure: the live state is untouched.
    pub fn snapped_to_targets(&self) -> Self {
        let mut settled = self.clone();
        for index in 0..settled.legs.len() {
            if let Some(leg) = settled.legs[index].take() {
                settled.progress[index] = leg.to;
            }
        }
        settled.popout.snap_to_target();
        settled.toasts.snap_to_target();
        settled
    }

    /// The popout's own leg-in-flight check (the private leg stays
    /// encapsulated in [`PopoutState`]; animating is all the pace timer
    /// needs).
    fn popout_leg_in_flight(&self) -> bool {
        self.popout.is_animating()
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

    /// F16 S7: the change-triggered OSD open (the reference Wrapper's
    /// `show()`): the panel peeks — never modal, the reference's OSD is
    /// a passive surface — and the hideDelay deadline arms unless the
    /// pointer already hovers the panel (the reference timer's own
    /// hovered re-check at the trigger). Hover cancels the deadline;
    /// leaving re-arms the ordinary leave grace; a re-fire restarts it
    /// (the reference's `timer.restart()`); a modal drawer suppresses
    /// the panel entirely (the reference's `!(screenState.utilities…)`).
    pub fn announce(&mut self, drawer: Drawer, hide_delay_ms: u64, now: Duration) -> bool {
        if self.is_modal() {
            return false;
        }
        // F16 S14: a re-fire while this drawer already owns the screen only
        // restarts the hideDelay (the reference `timer.restart()`) — it must
        // never close_all and reopen it, which restarted the open leg on
        // every brightness motion and made a fast drag stutter.
        let already = self.peek == Some(drawer) && self.open[drawer.index()];
        if !already {
            self.close_all(now);
            self.set_target(drawer, true, now);
            self.peek = Some(drawer);
        }
        if !self.hovered[drawer.index()] {
            self.leave = Some(Leave { drawer, at: now + Duration::from_millis(hide_delay_ms) });
        }
        !already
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
        // F16 T3: the popout's grace fires with the drawers' own.
        self.popout.expire_due_leave(now);
    }

    /// The pointer is back on a still-peeked drawer's hot edge (the
    /// reference's `peek()` re-firing on edge re-entry): an armed leave
    /// deadline cancels — a pointer resting on the edge keeps the peek
    /// open — and nothing else moves. Re-fires for a drawer that is not
    /// the peek (or with nothing armed) are no-ops.
    pub fn keep_peek(&mut self, drawer: Drawer) {
        if self.peek == Some(drawer) {
            self.leave = None;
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
        // F16 T4 (S5, L12 d): a direct close retires the peek memory too.
        // Keeping it left `keep_peek` as the pointer's next transition, so
        // the hot edge could never reopen after Escape or an owner transfer.
        if self.peek == Some(drawer) {
            self.peek = None;
            self.leave = None;
        }
    }

    /// Adopts reloaded motion timings (a live `[desktop.motion]` config
    /// change) while preserving every bit of drawer state: open targets,
    /// in-flight legs, progress, hover and peek memory. An in-flight leg
    /// keeps its recorded start and duration — the new pace applies from
    /// the next transition on, never mid-flight. The popout adopts the
    /// same rule.
    pub fn reload_motion(&mut self, motion: MotionConfig) {
        self.popout.reload_motion(motion.clone());
        self.toasts.reload_motion(motion.clone());
        self.motion = motion;
    }

    /// Advances every in-flight animation to `now`. Progress clamps at
    /// its target and the leg retires; grace deadlines are NOT fired
    /// here — drive [`Self::expire_due_leave`] for those. The popout's
    /// leg advances with the rest.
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
        self.popout.tick(now);
        self.toasts.drive(now);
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
        // F16 T3: the popout closes with the rest — a direct open, a
        // hot-edge peek and the OSD announce all own the screen.
        self.popout.close(now);
    }

    /// Arms one `leave_ms` grace deadline. Re-arming restarts the full
    /// delay, like the reference timer's `restart()`. F16 T4: an ENGAGED
    /// launcher never arms — the user typed into the peeked drawer, and
    /// moving the pointer away must not close it (the engagement bit is
    /// cleared with the target, so it can only hold while the launcher
    /// is the open drawer).
    fn arm_leave(&mut self, drawer: Drawer, now: Duration) {
        if self.engaged {
            return;
        }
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
        // F16 T4: a closing launcher retires the engagement bit with the
        // grab — every close path funnels through this retarget.
        if !open && drawer == Drawer::Launcher {
            self.engaged = false;
        }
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
// Geometry bridge: progress + config -> measured reference spans (T5 S1-S2)
// ---------------------------------------------------------------------------

/// The pinned theme's OPEN transition, verbatim: a CSS `cubic-bezier`
/// through `(0.05, 0.7)` and `(0.1, 1.0)` — it leaves fast and settles
/// gently (`theme.rs`, over the library's OutCubic default).
pub const OPEN_BEZIER: (f32, f32, f32, f32) = (0.05, 0.7, 0.1, 1.0);

/// The pinned theme's CLOSE transition, verbatim: it gathers pace and
/// thins out on the way back.
pub const CLOSE_BEZIER: (f32, f32, f32, f32) = (0.3, 0.0, 0.8, 0.15);

/// The OSD panel's change-open linger (F16 S7): the reference
/// `Config.osd.hideDelay` default. A device change announces the panel;
/// this is how long it stays without a pointer on it (hover cancels,
/// leaving re-arms the ordinary leave grace).
pub const OSD_HIDE_DELAY_MS: u64 = 2_000;

/// The dashboard drawer's full size, border band included (reference
/// `Tab::Dashboard::size()`).
pub const DASHBOARD_SIZE: (f32, f32) = (800.0, 446.0);

/// The launcher drawer's width (reference `launcher::WIDTH`, `px(520)`
/// at its 21/16 scale).
pub const LAUNCHER_WIDTH: f32 = 683.0;

/// The launcher drawer's corners and fillets (reference `launcher::RADIUS`).
pub const LAUNCHER_RADIUS: f32 = 32.8125;

/// The session drawer's `(depth, height)` (reference `side::SESSION`).
pub const SESSION_SIZE: (f32, f32) = (88.0, 488.0);

/// The notification drawer's width in the top-right corner (reference
/// `side::NOTES_W`).
pub const NOTES_WIDTH: f32 = 372.0;

impl DrawerSizes {
    /// The pinned reference's measured boxes (the Ink preset): the
    /// Dashboard tab, the launcher's four in-view rows with its border
    /// band, one notification row (card height + 16), and the controls
    /// page's all-rows height (14 + 3×36 + 2×12 + 14). The shell
    /// re-measures from the output's content on every draw; these keep
    /// the boot replans stable at the reference's own values.
    pub fn reference() -> Self {
        Self {
            dashboard: DASHBOARD_SIZE,
            launcher_width: LAUNCHER_WIDTH,
            launcher_height: 325.0,
            notes_height: 200.0,
            controls_height: 160.0,
            // F17 T14: the toast stack boots at one note card (the
            // corner's top padding + NOTE_CARD_H + the 16px margin).
            toasts_depth: 92.0,
            // F16 T3: the popout boots at the audio page's reference box;
            // every draw re-measures from the live content.
            popout: (crate::render::popout::WIDTH, 160.0),
        }
    }
}

/// The eased drawer depth at `progress` — a leg's linear time fraction
/// — exactly as the reference renders it: the OPEN or CLOSE cubic-bezier
/// (`opening`) evaluated there, endpoints exact.
pub fn eased(progress: f32, opening: bool) -> f32 {
    bezier_at(progress, if opening { OPEN_BEZIER } else { CLOSE_BEZIER })
}

/// The CSS `cubic-bezier` through `(x1, y1)` and `(x2, y2)`, evaluated at
/// `x` — a faithful port of the reference solver: the x controls clamp
/// into 0..=1, the curve parameter is found by 32 bisection steps on the
/// x curve, and the endpoints return exactly.
fn bezier_at(x: f32, (x1, y1, x2, y2): (f32, f32, f32, f32)) -> f32 {
    let x = if x.is_nan() { 1.0 } else { x.clamp(0.0, 1.0) };
    if x == 0.0 || x == 1.0 {
        return x;
    }
    let (x1, x2) = (x1.clamp(0.0, 1.0), x2.clamp(0.0, 1.0));
    let at = |p0: f32, p1: f32, p2: f32, p3: f32, s: f32| {
        let r = 1.0 - s;
        r * r * r * p0 + 3.0 * r * r * s * p1 + 3.0 * r * s * s * p2 + s * s * s * p3
    };
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..32 {
        let middle = (low + high) / 2.0;
        if at(0.0, x1, x2, 1.0, middle) < x {
            low = middle;
        } else {
            high = middle;
        }
    }
    at(0.0, y1, y2, 1.0, (low + high) / 2.0)
}

/// The drawer boxes the reference measures at runtime: the dashboard
/// page's size (the pinned Dashboard tab is [`DASHBOARD_SIZE`]), the
/// launcher's content height (reference `launcher::height` — with its
/// four in-view rows and the border band the pinned value is 325.0),
/// the notification center's height (reference `notes_height` —
/// card height + 16), and the controls page's height beside the bar
/// (reference `control::height` — the level rows' padding + rows +
/// gaps + padding, 160 with all three rows). Nothing is defaulted: the
/// caller measures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawerSizes {
    pub dashboard: (f32, f32),
    /// The launcher's measured width: the pinned [`LAUNCHER_WIDTH`] for
    /// the app page, the carousel's own width when the `>wallpaper`
    /// picker shows (the reference widens the launcher there).
    pub launcher_width: f32,
    pub launcher_height: f32,
    pub notes_height: f32,
    pub controls_height: f32,
    /// F17 T14: the toast stack's measured depth (logical px) — pinned
    /// at boot (one note card), re-measured by the frame's draw into the
    /// toast presence's own morph, the popout's extent rule.
    pub toasts_depth: f32,
    /// F16 T3: the popout box's measured `(width, height)` — the page's
    /// own [`crate::render::popout::page_size`], re-measured every draw
    /// like the launcher's rows.
    pub popout: (f32, f32),
}

/// One drawer's measured spans for the frame and the strips: what
/// [`crate::desktop::frame::FrameGeometry`] consumes per edge, plus the
/// notification corner (a `(width, depth)` pair pinned to the top-right
/// corner — the reference `Frame::corner`), the controls drawer beside
/// the bar (F15 T7), and the bottom drawer's own
/// radius (the launcher draws at the reference's 21/16 scale; every
/// other span leaves `radius` 0 for the profile's fallback).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawerSpans {
    pub top: frame::Span,
    pub corner: (f32, f32),
    pub right: frame::Span,
    pub bottom: frame::Span,
    pub bottom_radius: f32,
    /// The controls drawer: `from..to` down the left edge, `depth` the
    /// wall's distance from the SCREEN's left edge (the frame's left
    /// carve runs rail..depth and only opens past the rail band).
    pub left: frame::Span,
    /// The OSD panel (F16 S7): `from..to` down the right edge, `depth`
    /// inward like the session — its smaller neighbor, never shown
    /// beside it (the two share the edge; the panel yields).
    pub osd: frame::Span,
    /// F16 T3: the rail popout (S1) — `from..to` down the LEFT edge,
    /// `depth` inward from the SCREEN's left edge (rail + box width,
    /// the controls drawer's own convention), centered on the hovered
    /// rail item and clamped into the screen. Its smaller neighbor on
    /// the same edge: a showing controls drawer owns the edge and the
    /// popout yields (one left box at every instant).
    pub popout: frame::Span,
}

impl DrawerSpans {
    /// The bounding box of two span sets (S27): what the strips must
    /// COVER to paint either the shown spans or the settled targets.
    /// Per drawer: a `CLOSED` partner yields the other; two open spans
    /// union `from..to` along the edge, take the deeper wall, and keep
    /// the wider radius (rounding only shapes the hole's cutout
    /// corners; the union shows at settle, where the two sets coincide).
    /// The corner unions both axes; the launcher's radius takes the max.
    pub fn union(&self, target: &Self) -> Self {
        Self {
            top: frame::Span::union(self.top, target.top),
            corner: (self.corner.0.max(target.corner.0), self.corner.1.max(target.corner.1)),
            right: frame::Span::union(self.right, target.right),
            bottom: frame::Span::union(self.bottom, target.bottom),
            bottom_radius: self.bottom_radius.max(target.bottom_radius),
            left: frame::Span::union(self.left, target.left),
            osd: frame::Span::union(self.osd, target.osd),
            popout: frame::Span::union(self.popout, target.popout),
        }
    }
}

/// Maps drawer progress and the configured profile to the measured
/// reference frame spans for one output on a `screen`. `None` when the
/// profile is disabled — an off desktop never grows spans. Depths follow
/// the eased progress; the reference's cross-drawer rules hold at every
/// instant, mid-flight included: the top corner owns the top-right
/// (the dashboard clamps before it), the corner owns the right edge down
/// to its depth (the session clamps below it), the controls drawer owns
/// the band beside the bar (the top and bottom boxes clamp to its
/// wall), and the bottom-right
/// seam goes to the deeper drawer.
pub fn frame_spans(
    config: &DesktopConfig,
    screen: (u32, u32),
    sizes: &DrawerSizes,
    state: &DrawerState,
) -> Option<DrawerSpans> {
    if !config.enabled {
        return None;
    }
    let (w, h) = (screen.0.max(1) as f32, screen.1.max(1) as f32);
    let (rail, border) = (config.rail.width as f32, config.frame.border as f32);
    let (top_run, side_run) = ((rail, w - border), (border, h - border));
    let mid = (w + rail - border) / 2.0;
    let depth = |drawer| state.eased_depth(drawer).max(0.0);

    // The notification corner (reference `Motion::frame_corner()`): the
    // width grows with the square root of the ease, the depth with the
    // ease itself, then clamped into the small-output envelope.
    let n = depth(Drawer::Notifications);
    let mut corner_w = (NOTES_WIDTH * n.min(1.0).sqrt())
        .min(w - rail)
        .min(top_run.1 - top_run.0)
        .max(0.0);
    let mut corner_d = (n * sizes.notes_height).min(h - border).max(0.0);
    // The reference hole only cuts a corner past half a pixel over the
    // band; below that it does not exist, clamps included.
    let corner_shows = corner_w > border + 0.5 && corner_d > border + 0.5;
    if !corner_shows {
        corner_w = 0.0;
        corner_d = 0.0;
    }
    // F17 T14: the toast stack — the corner's other tenant. The box
    // rides the toast presence through the SAME growth language (width
    // with the square root of the ease, depth with the ease), and the
    // two tenants share the corner: the deeper box owns it at every
    // instant, so an open notifications drawer simply covers the toasts
    // and they reappear when it closes.
    let t = state.toasts().eased();
    let toast_w = (NOTES_WIDTH * t.min(1.0).sqrt())
        .min(w - rail)
        .min(top_run.1 - top_run.0)
        .max(0.0);
    let toast_d = (t * sizes.toasts_depth.max(0.0)).min(h - border).max(0.0);
    let toast_shows = toast_w > border + 0.5 && toast_d > border + 0.5;
    if toast_shows {
        corner_w = corner_w.max(toast_w);
        corner_d = corner_d.max(toast_d);
    }
    let corner_shows = corner_w > border + 0.5 && corner_d > border + 0.5;
    if !corner_shows {
        corner_w = 0.0;
        corner_d = 0.0;
    }

    // Left (controls, F15 T7 — the reference drawer beside the bar):
    // centered on the screen height, its wall measured from the SCREEN's
    // left edge so the eased width grows from the rail band outward (the
    // frame's left carve runs rail..depth and only opens past the rail).
    // Inert below the rail + half a pixel, exactly like every edge.
    let left = centered_span(
        side_run,
        h / 2.0,
        sizes.controls_height,
        rail + depth(Drawer::Controls) * CONTROLS_WIDTH,
        0.0,
        w - rail,
        rail,
    );
    let controls_shows = left != frame::Span::CLOSED;

    // F16 T3: the popout — the left edge's second box, attached to the
    // rail and vertically centered on the hovered rail item (`center`),
    // clamped into the screen like every box. The controls drawer wins
    // the edge (modal blocks the popout's state anyway); one left box at
    // every instant, the session/osd rule. F16 S9: the box's own height
    // morphs between pages and a not-ready page (a tray menu fetching)
    // shows nothing.
    let popout = if controls_shows || !state.popout.ready() {
        frame::Span::CLOSED
    } else {
        let eased = state.popout.eased().max(0.0);
        centered_span_clamped(
            side_run,
            state.popout.center(),
            state.popout.height_or(sizes.popout.1),
            rail + eased * sizes.popout.0,
            0.0,
            w - rail,
            rail,
        )
    };

    // Top (dashboard, reference `Motion::top()`): centered on the frame
    // mid, depth eased. The corner owns the top-right band at every
    // instant, so the dashboard never runs under it, mid-switch included;
    // the controls drawer likewise owns the band beside the bar, so the
    // top and bottom boxes start at its wall.
    let mut top = centered_span(
        top_run,
        mid,
        sizes.dashboard.0,
        depth(Drawer::Dashboard) * sizes.dashboard.1,
        0.0,
        h - border,
        border,
    );
    if corner_shows {
        top.to = top.to.min(w - corner_w);
        if top.to <= top.from {
            top = frame::Span::CLOSED;
        }
    }
    if controls_shows {
        top.from = top.from.max(left.depth);
        if top.to <= top.from {
            top = frame::Span::CLOSED;
        }
    }

    // Right (session, reference `Motion::right()`): centered on the
    // screen height; below a showing corner's reach.
    let mut right = centered_span(
        side_run,
        h / 2.0,
        SESSION_SIZE.1,
        depth(Drawer::Session) * SESSION_SIZE.0,
        0.0,
        w - rail,
        border,
    );
    if corner_shows {
        right.from = right.from.max(corner_d);
        if right.to <= right.from {
            right = frame::Span::CLOSED;
        }
    }
    let right_shows = right != frame::Span::CLOSED;

    // F16 S7: the OSD panel — the right edge's second box, centered on
    // the screen like its big neighbor but only the panel's own size.
    // It yields to the session box: the two share the edge and must
    // never overlap (S7). The state machine already keeps them apart —
    // a modal session blocks peeks and announcements, and opening the
    // session closes the peek — so the clamp only ever bites on the
    // crossfade instant (the session opening while the panel closes).
    let osd = if right_shows {
        frame::Span::CLOSED
    } else {
        centered_span(
            side_run,
            h / 2.0,
            OSD_SIZE.1,
            depth(Drawer::Osd) * OSD_SIZE.0,
            0.0,
            w - rail,
            border,
        )
    };

    // Bottom (launcher, reference `Motion::bottom()`): centered on the
    // frame mid at its own 21/16 radius.
    let mut bottom = centered_span(
        top_run,
        mid,
        sizes.launcher_width,
        depth(Drawer::Launcher) * sizes.launcher_height,
        LAUNCHER_RADIUS,
        h - border,
        border,
    );
    if controls_shows {
        bottom.from = bottom.from.max(left.depth);
        if bottom.to <= bottom.from {
            bottom = frame::Span::CLOSED;
        }
    }

    // The bottom-right seam (launcher × session): the deeper drawer
    // keeps its extent, the shallower clips before it — the session
    // ends above the launcher's bottom band, the launcher stops short
    // of the session's right band. Tie: launcher yields. One clamp,
    // decided once — never a feedback loop.
    let bottom_shows = bottom != frame::Span::CLOSED;
    if bottom_shows && right_shows
        && bottom.to > w - right.depth
        && right.to > h - bottom.depth
    {
        if bottom.depth >= right.depth {
            right.to = right.to.min(h - bottom.depth);
            if right.to <= right.from {
                right = frame::Span::CLOSED;
            }
        } else {
            bottom.to = bottom.to.min(w - right.depth);
            if bottom.to <= bottom.from {
                bottom = frame::Span::CLOSED;
            }
        }
    }

    Some(DrawerSpans {
        top,
        corner: (corner_w, corner_d),
        right,
        bottom,
        bottom_radius: LAUNCHER_RADIUS,
        left,
        osd,
        popout,
    })
}

/// One drawer box: `extent` centered on `center` within the edge's
/// `run` (shrunk, centered, when the run is shorter — the small-output
/// clamp), `depth` inward capped at `depth_max`. Inert below the
/// reference threshold (half a pixel over the edge thickness), so an
/// idle bridge adds exactly nothing.
fn centered_span(
    run: (f32, f32),
    center: f32,
    extent: f32,
    depth: f32,
    radius: f32,
    depth_max: f32,
    thickness: f32,
) -> frame::Span {
    let depth = depth.max(0.0).min(depth_max.max(0.0));
    if depth <= thickness + 0.5 {
        return frame::Span::CLOSED;
    }
    let extent = extent.min((run.1 - run.0).max(0.0));
    let from = (center - extent / 2.0).max(run.0);
    let to = (center + extent / 2.0).min(run.1);
    if to <= from {
        return frame::Span::CLOSED;
    }
    frame::Span { from, to, depth, radius }
}

/// One drawer box that slides to stay inside its edge: `extent` centered
/// on `center`, the CENTER clamped into the run so the box keeps its full
/// extent at the screen edge (the reference `ClipWrapper`'s y rule: shift,
/// never squash). Falls back to [`centered_span`]'s shrink when the run
/// itself is shorter than the box.
fn centered_span_clamped(
    run: (f32, f32),
    center: f32,
    extent: f32,
    depth: f32,
    radius: f32,
    depth_max: f32,
    thickness: f32,
) -> frame::Span {
    let length = (run.1 - run.0).max(0.0);
    let extent = extent.min(length);
    let center = if length >= extent {
        clamp_ordered(
            center,
            run.0 + extent / 2.0,
            run.1 - extent / 2.0,
            (run.0 + run.1) / 2.0,
        )
    } else {
        (run.0 + run.1) / 2.0
    };
    centered_span(run, center, extent, depth, radius, depth_max, thickness)
}

/// `value.clamp(min, max)` that cannot abort the shell: unordered or NaN
/// bounds (a box on a screen shorter than the frame border, where the run
/// itself is inverted) fall back to the box's own midpoint rule instead.
/// Valid bounds keep the exact `clamp` behaviour.
fn clamp_ordered(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if min <= max {
        value.clamp(min, max)
    } else {
        fallback
    }
}

/// A hot-edge hover zone: `offset` along `edge` from its start (x for
/// the top/bottom edges, y for the right edge), `extent` wide, opening
/// `drawer` (the reference's `hot_edge` spans, measured, uneased).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeTrigger {
    pub edge: frame::Edge,
    pub drawer: Drawer,
    pub offset: u32,
    pub extent: u32,
}

/// The hot-edge zones for one output, in reference order. Empty unless
/// the profile is enabled AND `desktop.hot_edges` is on — the edges are
/// the only things the flag gates; drawers still open directly.
pub fn hot_edge_triggers(
    config: &DesktopConfig,
    screen: (u32, u32),
    sizes: &DrawerSizes,
) -> Vec<EdgeTrigger> {
    if !config.enabled || !config.hot_edges {
        return Vec::new();
    }
    // Reference `overlay()` hot-edge spans: measured, uneased, in the
    // same order. The reference's fifth edge (the top-left corner over
    // the bar, a Media-tab shortcut) belongs with the T6 dashboard tabs.
    let (w, h) = (screen.0.max(1) as f32, screen.1.max(1) as f32);
    let mid =
        |width: f32| ((w + config.rail.width as f32 - config.frame.border as f32 - width) / 2.0) as u32;
    vec![
        EdgeTrigger {
            edge: frame::Edge::Top,
            drawer: Drawer::Dashboard,
            offset: mid(sizes.dashboard.0),
            extent: sizes.dashboard.0 as u32,
        },
        EdgeTrigger {
            edge: frame::Edge::Top,
            drawer: Drawer::Notifications,
            offset: (w - NOTES_WIDTH) as u32,
            extent: NOTES_WIDTH as u32,
        },
        EdgeTrigger {
            edge: frame::Edge::Bottom,
            drawer: Drawer::Launcher,
            offset: mid(sizes.launcher_width),
            extent: sizes.launcher_width as u32,
        },
        EdgeTrigger {
            edge: frame::Edge::Right,
            // F16 S7: the right edge peeks the OSD panel — volume and
            // brightness — never the session buttons; the session opens
            // only from the rail's power button.
            drawer: Drawer::Osd,
            offset: ((h - OSD_SIZE.1) / 2.0) as u32,
            extent: OSD_SIZE.1 as u32,
        },
    ]
}

/// The drawer whose hot-edge zone contains an output-space `point`
/// (logical px), in reference order. A zone only matches inside its
/// edge's frame band — the pointer can only rest there by riding the
/// strip's input region — and within `offset..offset + extent` along the
/// edge (the reference's measured, uneased hot-edge spans).
pub fn edge_drawer_at(
    triggers: &[EdgeTrigger],
    screen: (u32, u32),
    border: u32,
    point: (f32, f32),
) -> Option<Drawer> {
    let (w, h) = (screen.0.max(1) as f32, screen.1.max(1) as f32);
    let (x, y) = (point.0, point.1);
    for trigger in triggers {
        let in_band = match trigger.edge {
            frame::Edge::Top => y <= border as f32,
            frame::Edge::Bottom => y >= h - border as f32,
            frame::Edge::Right => x >= w - border as f32,
            frame::Edge::Left => x <= border as f32,
        };
        let along = if matches!(trigger.edge, frame::Edge::Top | frame::Edge::Bottom) { x } else { y };
        let run = trigger.offset as f32..=(trigger.offset + trigger.extent) as f32;
        if in_band && run.contains(&along) {
            return Some(trigger.drawer);
        }
    }
    None
}

/// The drawer whose shown box contains an output-space `point` (logical
/// px): the eased spans as actually drawn, the corner first (it owns the
/// top-right at every instant), then top, right, bottom and the
/// controls box beside the bar. `None` means
/// plain frame or wallpaper — a peeked drawer must not hover from there.
pub fn drawer_at(spans: &DrawerSpans, screen: (u32, u32), point: (f32, f32)) -> Option<Drawer> {
    let (w, h) = (screen.0.max(1) as f32, screen.1.max(1) as f32);
    let (x, y) = (point.0, point.1);
    let (corner_w, corner_d) = spans.corner;
    if corner_w > 0.0 && corner_d > 0.0 && x >= w - corner_w && y <= corner_d {
        return Some(Drawer::Notifications);
    }
    if spans.top != frame::Span::CLOSED
        && x >= spans.top.from
        && x <= spans.top.to
        && y <= spans.top.depth
    {
        return Some(Drawer::Dashboard);
    }
    if spans.osd != frame::Span::CLOSED
        && x >= w - spans.osd.depth
        && y >= spans.osd.from
        && y <= spans.osd.to
    {
        return Some(Drawer::Osd);
    }
    if spans.right != frame::Span::CLOSED
        && x >= w - spans.right.depth
        && y >= spans.right.from
        && y <= spans.right.to
    {
        return Some(Drawer::Session);
    }
    if spans.bottom != frame::Span::CLOSED
        && x >= spans.bottom.from
        && x <= spans.bottom.to
        && y >= h - spans.bottom.depth
    {
        return Some(Drawer::Launcher);
    }
    if spans.left != frame::Span::CLOSED
        && x <= spans.left.depth
        && y >= spans.left.from
        && y <= spans.left.to
    {
        return Some(Drawer::Controls);
    }
    None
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
    fn is_animating_tracks_only_in_flight_legs() {
        let mut s = state();
        assert!(!s.is_animating(), "idle: nothing in flight");
        s.edge_enter(Drawer::Dashboard, ms(0));
        assert!(s.is_animating(), "the open leg runs");
        s.tick(ms(420));
        assert!(!s.is_animating(), "settled open");
        s.edge_leave(Drawer::Dashboard, ms(420));
        assert!(!s.is_animating(), "an armed grace is not an animation");
        assert_eq!(s.next_wakeup(), Some(ms(640)), "the grace keeps its deadline");
        s.expire_due_leave(ms(640));
        assert!(s.is_animating(), "the close leg runs");
        s.tick(ms(640 + 240));
        assert!(!s.is_animating());
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn keep_peek_cancels_only_a_still_peeked_drawer_s_deadline() {
        let mut s = state();
        s.edge_enter(Drawer::Launcher, ms(0));
        s.tick(ms(1_000));
        s.edge_leave(Drawer::Launcher, ms(1_000));
        s.keep_peek(Drawer::Launcher);
        assert_eq!(s.next_wakeup(), None, "armed grace canceled");
        assert_eq!(s.peeked(), Some(Drawer::Launcher));
        assert!(s.is_open(Drawer::Launcher));
        // Re-fires with nothing armed stay harmless.
        s.keep_peek(Drawer::Launcher);
        assert_eq!(s.next_wakeup(), None);
        // Another drawer's name cannot cancel a fresh deadline.
        s.edge_leave(Drawer::Launcher, ms(2_000));
        s.keep_peek(Drawer::Dashboard);
        assert_eq!(s.next_wakeup(), Some(ms(2_220)), "wrong drawer cannot cancel");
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

    // -- F16 T4 (S5): the keyboard grab and the engagement bit -----------

    /// Opens the launcher drawer directly and settles it (a modal open —
    /// the rail logo or a click's path).
    fn open_launcher(s: &mut DrawerState, at: u64) {
        s.open_direct(Drawer::Launcher, ms(at));
        s.tick(ms(at + 420));
    }

    /// Opens the launcher as a peek (the bottom hot edge's path) and
    /// settles it.
    fn peek_launcher(s: &mut DrawerState, at: u64) {
        s.edge_enter(Drawer::Launcher, ms(at));
        s.tick(ms(at + 420));
    }

    #[test]
    fn the_keyboard_grab_follows_the_launcher_drawer_alone() {
        let mut s = state();
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "idle strips keep the None reservation");
        // No other drawer EVER takes the keyboard — the modal dashboard,
        // the session, the OSD panel: all Free.
        for drawer in [Drawer::Dashboard, Drawer::Session, Drawer::Notifications, Drawer::Controls, Drawer::Osd] {
            let mut s = state();
            s.open_direct(drawer, ms(0));
            assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "{drawer:?} never grabs");
            let mut p = state();
            p.edge_enter(drawer, ms(0));
            assert_eq!(p.keyboard_grab(), KeyboardGrab::Free, "a peeked {drawer:?} never grabs");
        }
        // The launcher grabs on a direct open…
        open_launcher(&mut s, 0);
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Launcher);
        // …and on a peek.
        let mut p = state();
        peek_launcher(&mut p, 0);
        assert_eq!(p.keyboard_grab(), KeyboardGrab::Launcher);
    }

    #[test]
    fn every_close_path_releases_the_keyboard() {
        // Escape / IPC close: a direct close retires the target.
        let mut s = state();
        open_launcher(&mut s, 0);
        s.close_direct(Drawer::Launcher, ms(420));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "Escape and launch release");
        // Toggling the logo on an open drawer: the toggle closes.
        let mut s = state();
        open_launcher(&mut s, 0);
        s.toggle(Drawer::Launcher, ms(420));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "the logo toggle releases");
        // Another drawer opening (a rail press): close_all retires the
        // launcher with the rest.
        let mut s = state();
        open_launcher(&mut s, 0);
        s.open_direct(Drawer::Dashboard, ms(420));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "another direct drawer releases");
        let mut s = state();
        open_launcher(&mut s, 0);
        s.toggle(Drawer::Session, ms(420));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "another toggle releases");
        // Another drawer's hot edge: a peek's close_all retires a peeked
        // launcher (a modal one refuses the edge instead — covered by the
        // announcement case below).
        let mut s = state();
        peek_launcher(&mut s, 0);
        s.edge_enter(Drawer::Dashboard, ms(420));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "another peek releases");
        // The OSD's device-change announcement: close_all + its own peek.
        // A PEEKED launcher is not modal, so the announcement goes
        // through and retires it.
        let mut s = state();
        peek_launcher(&mut s, 0);
        s.announce(Drawer::Osd, 2_000, ms(420));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "an OSD announcement releases");
        // An announced OSD while the launcher is MODAL: the announcement
        // is refused, the launcher keeps its grab.
        let mut s = state();
        open_launcher(&mut s, 0);
        s.announce(Drawer::Osd, 2_000, ms(420));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Launcher);
        // The untouched peek's leave grace: the expiry closes the peek.
        let mut s = state();
        peek_launcher(&mut s, 0);
        s.set_hover(Drawer::Launcher, true, ms(420));
        s.set_hover(Drawer::Launcher, false, ms(430));
        assert_eq!(s.next_wakeup(), Some(ms(430 + 220)), "the untouched peek arms its grace");
        s.expire_due_leave(ms(430 + 220));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "the leave grace releases");
        // A close that goes through the drawer's own press (the row
        // launch) rides close_direct — same release, covered above.
        // Closing mid-flight releases too (the target flips, not the
        // animation's end).
        let mut s = state();
        s.open_direct(Drawer::Launcher, ms(0));
        s.tick(ms(100));
        s.close_direct(Drawer::Launcher, ms(100));
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free, "a mid-flight close releases at once");
    }

    #[test]
    fn typing_cancels_an_already_armed_leave_grace() {
        // The pointer left the peeked launcher and armed its grace; the
        // user then types. The armed deadline must be cancelled, not fired
        // under the query (defect 7 of the L8 review).
        let mut s = state();
        peek_launcher(&mut s, 0);
        s.set_hover(Drawer::Launcher, true, ms(420));
        s.set_hover(Drawer::Launcher, false, ms(430));
        assert_eq!(s.next_wakeup(), Some(ms(430 + 220)), "pointer-away armed the grace");
        s.set_engaged(true);
        assert_eq!(s.next_wakeup(), None, "typing cancels the armed deadline");
        s.expire_due_leave(ms(10_000));
        assert!(s.is_open(Drawer::Launcher), "the typed drawer survives the old deadline");
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Launcher);
    }

    #[test]
    fn an_engaged_launcher_never_arms_a_leave_grace() {
        // Typed: pointer away arms nothing — the drawer stays open under
        // the user's query.
        let mut s = state();
        peek_launcher(&mut s, 0);
        s.set_hover(Drawer::Launcher, true, ms(420));
        s.set_engaged(true);
        s.set_hover(Drawer::Launcher, false, ms(430));
        s.edge_leave(Drawer::Launcher, ms(430));
        assert_eq!(s.next_wakeup(), None, "an engaged drawer ignores pointer-away");
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Launcher);
        s.expire_due_leave(ms(10_000));
        assert!(s.is_open(Drawer::Launcher), "still open long after the pointer left");
        // An untouched peek arms exactly as before (the control).
        let mut u = state();
        peek_launcher(&mut u, 0);
        u.set_hover(Drawer::Launcher, true, ms(420));
        u.set_hover(Drawer::Launcher, false, ms(430));
        assert_eq!(u.next_wakeup(), Some(ms(430 + 220)));
    }

    #[test]
    fn closing_clears_the_engagement_bit_for_the_next_open() {
        let mut s = state();
        open_launcher(&mut s, 0);
        s.set_engaged(true);
        assert!(s.engaged());
        s.close_direct(Drawer::Launcher, ms(420));
        assert!(!s.engaged(), "every close path clears the bit with the grab");
        // The next open starts clean: a pointer-away closes again.
        peek_launcher(&mut s, 1_000);
        s.set_hover(Drawer::Launcher, true, ms(1_420));
        s.set_hover(Drawer::Launcher, false, ms(1_430));
        assert_eq!(s.next_wakeup(), Some(ms(1_430 + 220)), "the fresh peek closes on leave");
    }

    #[test]
    fn engagement_cannot_outlive_the_grab_through_any_opener() {
        // close_all paths (another drawer opening) clear the bit too.
        let mut s = state();
        open_launcher(&mut s, 0);
        s.set_engaged(true);
        s.open_direct(Drawer::Session, ms(420));
        assert!(!s.engaged());
        // The grace expiry also retires it.
        let mut s = state();
        peek_launcher(&mut s, 0);
        s.set_engaged(true);
        s.toggle(Drawer::Launcher, ms(420));
        assert!(!s.engaged());
        assert_eq!(s.keyboard_grab(), KeyboardGrab::Free);
    }

    // -- Geometry bridge (T5 second slice) --------------------------------

    use crate::desktop::drawer::{
        CLOSE_BEZIER, DASHBOARD_SIZE, LAUNCHER_RADIUS, NOTES_WIDTH, OPEN_BEZIER,
        SESSION_SIZE, DrawerSizes, EdgeTrigger,
    };
    use crate::desktop::frame::{self, FrameGeometry};

    /// The Ink preset profile on a 1920×1080 screen.
    fn ink_profile() -> DesktopConfig {
        let mut config = DesktopConfig::default();
        config.enabled = true;
        config
    }

    fn screen() -> (u32, u32) {
        (1920, 1080)
    }

    /// Reference-measured sizes: the pinned Dashboard tab, the launcher
    /// with its four in-view rows, a notification center of one
    /// 184 px card row (184 + 16 = 200), and the controls page's
    /// all-rows height (160).
    fn sizes() -> DrawerSizes {
        DrawerSizes {
            dashboard: DASHBOARD_SIZE,
            launcher_width: LAUNCHER_WIDTH,
            launcher_height: 325.0,
            notes_height: 200.0,
            controls_height: 160.0,
            toasts_depth: 92.0,
            popout: (crate::render::popout::WIDTH, crate::render::popout::WIDTH - 120.0),
        }
    }

    fn popout_width() -> f32 {
        sizes().popout.0
    }

    fn popout_height() -> f32 {
        sizes().popout.1
    }

    fn spans_on(state: &DrawerState) -> DrawerSpans {
        frame_spans(&ink_profile(), screen(), &sizes(), state).expect("enabled profile spans")
    }

    fn open_settled(drawer: Drawer) -> DrawerState {
        let mut s = state();
        s.open_direct(drawer, ms(0));
        s.tick(ms(1_000));
        s
    }

    /// A drawer a hot edge peeked, settled open — the peek semantics,
    /// not the modal `open_direct`.
    fn open_peeked(drawer: Drawer) -> DrawerState {
        let mut s = state();
        s.edge_enter(drawer, ms(0));
        s.tick(ms(1_000));
        s
    }

    #[test]
    fn an_osd_peek_opens_a_centered_right_edge_span() {
        let spans = spans_on(&open_peeked(Drawer::Osd));
        let (w, h) = (screen().0 as f32, screen().1 as f32);
        assert!(spans.osd != frame::Span::CLOSED, "the panel shows");
        assert_eq!(spans.osd.depth, OSD_SIZE.0, "the panel's full depth");
        assert_eq!(spans.osd.to - spans.osd.from, OSD_SIZE.1, "the panel's full extent");
        let center = (spans.osd.from + spans.osd.to) / 2.0;
        assert!((center - h / 2.0).abs() < 0.5, "centered on the screen");
        assert_eq!(spans.right, frame::Span::CLOSED, "the session stays shut");
        // A short screen clamps the extent into the edge's run, still
        // centered.
        let tiny = (720_u32, 400_u32);
        let spans =
            frame_spans(&ink_profile(), tiny, &sizes(), &open_peeked(Drawer::Osd)).expect("spans");
        assert!(spans.osd != frame::Span::CLOSED);
        assert!(spans.osd.from >= 6.0 && spans.osd.to <= 394.0);
    }

    #[test]
    fn the_osd_panel_and_the_session_never_overlap() {
        // The session opens from the power button while the panel is
        // peeked: the crossfade's whole run, sampled — at most one
        // right-edge box at every instant (S7: they must never overlap).
        let mut s = state();
        s.edge_enter(Drawer::Osd, ms(0));
        s.tick(ms(1_000));
        s.toggle(Drawer::Session, ms(1_000));
        for step in [1_u64, 15, 60, 120, 200, 300, 500] {
            let mut mid = s.clone();
            mid.tick(ms(1_000 + step));
            let spans = frame_spans(&ink_profile(), screen(), &sizes(), &mid).expect("spans");
            assert!(
                !(spans.osd != frame::Span::CLOSED && spans.right != frame::Span::CLOSED),
                "step {step}: both right-edge boxes show: {spans:?}"
            );
        }
    }

    #[test]
    fn the_panel_box_contains_the_pointer_for_hover() {
        let spans = spans_on(&open_peeked(Drawer::Osd));
        let (w, h) = (screen().0 as f32, screen().1 as f32);
        assert_eq!(drawer_at(&spans, screen(), (w - 30.0, h / 2.0)), Some(Drawer::Osd));
        assert_eq!(
            drawer_at(&spans, screen(), (w - 30.0, h / 2.0 - 200.0)),
            None,
            "outside the panel's extent contains nothing"
        );
    }

    #[test]
    fn a_change_announces_the_panel_and_arms_the_hide_delay() {
        let mut s = state();
        s.announce(Drawer::Osd, 2_000, ms(0));
        assert_eq!(s.peeked(), Some(Drawer::Osd), "the panel peeks, never modal");
        assert!(!s.is_modal());
        // The next wakeup is the OPEN leg's own deadline; the hideDelay
        // rides behind it and fires exactly there.
        s.tick(ms(420));
        assert_eq!(s.next_wakeup(), Some(ms(2_000)), "the reference hideDelay");
        s.expire_due_leave(ms(2_000));
        assert!(!s.is_open(Drawer::Osd), "the panel hides at its deadline");
        s.tick(ms(2_240));
        close_to(s.progress(Drawer::Osd), 0.0);
        assert_eq!(s.next_wakeup(), None, "settled again");
    }

    #[test]
    fn hovering_the_panel_cancels_the_announced_deadline() {
        let mut s = state();
        s.announce(Drawer::Osd, 2_000, ms(0));
        s.tick(ms(420)); // settle the open first
        s.set_hover(Drawer::Osd, true, ms(420));
        assert_eq!(s.next_wakeup(), None, "hover cancels the hide");
        s.tick(ms(5_000));
        s.expire_due_leave(ms(5_000));
        assert!(s.is_open(Drawer::Osd), "hovered panels never self-hide");
        // Leaving re-arms the ordinary leave grace, not the hideDelay.
        s.set_hover(Drawer::Osd, false, ms(5_000));
        assert_eq!(s.next_wakeup(), Some(ms(5_220)));
    }

    #[test]
    fn a_re_fire_restarts_the_announced_deadline() {
        let mut s = state();
        s.announce(Drawer::Osd, 2_000, ms(0));
        s.tick(ms(1_500)); // the open settled long ago
        s.announce(Drawer::Osd, 2_000, ms(1_500));
        assert_eq!(s.next_wakeup(), Some(ms(3_500)), "the reference timer.restart()");
    }

    #[test]
    fn a_re_fire_keeps_the_open_leg_and_only_restarts_the_deadline() {
        // F16 S14: a brightness motion re-announces the OSD. While it is
        // already the peeked drawer the re-fire must not close_all and
        // reopen it (that restarted the open leg on every event and made a
        // fast drag stutter) — only the hideDelay restarts.
        let mut s = state();
        s.announce(Drawer::Osd, 2_000, ms(0));
        s.tick(ms(100)); // the open leg is mid-flight
        assert!(!s.announce(Drawer::Osd, 2_000, ms(100)), "nothing re-targeted");
        assert_eq!(
            s.next_wakeup(),
            Some(ms(420)),
            "the open leg keeps its original deadline"
        );
        s.tick(ms(420));
        assert_eq!(
            s.next_wakeup(),
            Some(ms(2_100)),
            "the hideDelay restarted from the re-fire"
        );
    }

    #[test]
    fn a_modal_drawer_suppresses_the_announcement() {
        let mut s = state();
        s.open_direct(Drawer::Session, ms(0));
        s.tick(ms(1_000)); // the session settled: a truly quiet state
        assert_eq!(s.next_wakeup(), None);
        s.announce(Drawer::Osd, 2_000, ms(1_000));
        assert!(!s.is_open(Drawer::Osd), "the session owns the screen");
        assert_eq!(s.peeked(), None);
        assert_eq!(s.next_wakeup(), None, "no deadline armed either");
    }

    #[test]
    fn the_pinned_transitions_carry_the_reference_bezier_curves() {
        assert_eq!(OPEN_BEZIER, (0.05, 0.7, 0.1, 1.0));
        assert_eq!(CLOSE_BEZIER, (0.3, 0.0, 0.8, 0.15));
    }

    #[test]
    fn easing_is_exact_at_the_ends_and_directional_in_between() {
        for opening in [true, false] {
            assert_eq!(eased(0.0, opening), 0.0, "open starts at zero exactly");
            assert_eq!(eased(1.0, opening), 1.0, "open lands exactly");
            assert_eq!(eased(1.5, opening), 1.0, "overshoot clamps");
        }
        // The pinned OPEN curve leaves fast; the pinned CLOSE curve
        // gathers pace before letting go — the halves are on either
        // side of a linear run.
        assert!(eased(0.5, true) > 0.5);
        assert!(eased(0.5, false) < 0.5);
    }

    #[test]
    fn drawer_depths_follow_the_eased_progress_not_the_raw_timeline() {
        let mut s = state();
        s.edge_enter(Drawer::Dashboard, ms(0));
        s.tick(ms(210)); // half the open time
        let spans = spans_on(&s);
        // Out-in bezier at half time is past halfway; the raw timeline
        // value 0.5 must not appear.
        assert!(spans.top.depth > 0.5 * DASHBOARD_SIZE.1);
        assert!((spans.top.depth - DASHBOARD_SIZE.1).abs() > 1.0);
    }

    #[test]
    fn an_idle_state_yields_no_extra_spans_at_all() {
        let spans = spans_on(&state());
        assert_eq!(spans.top, frame::Span::CLOSED);
        assert_eq!(spans.right, frame::Span::CLOSED);
        assert_eq!(spans.bottom, frame::Span::CLOSED);
        assert_eq!(spans.left, frame::Span::CLOSED);
        assert_eq!(spans.corner, (0.0, 0.0));
    }

    #[test]
    fn toast_toasts_own_the_corner_when_the_drawer_is_shut() {
        // A settled toast presence over a closed notifications drawer:
        // the SAME growth language as the drawer's corner (width with
        // the square root of the ease, depth with the ease).
        let mut s = state();
        s.toasts_mut().show(ms(0));
        s.toasts_mut().set_extent(sizes().toasts_depth, ms(0));
        s.toasts_mut().drive(ms(1_000));
        let spans = spans_on(&s);
        assert_eq!(spans.corner, (NOTES_WIDTH, sizes().toasts_depth));
        // The frame's half-pixel rule: below one card's depth the box
        // does not exist at all (the draw feeds measured depths through
        // DrawerSizes — the same seam this test drives by hand).
        let mut shallow_state = state();
        shallow_state.toasts_mut().show(ms(0));
        shallow_state.toasts_mut().set_extent(1.0, ms(0));
        shallow_state.toasts_mut().drive(ms(1_000));
        let mut shallow_sizes = sizes();
        shallow_sizes.toasts_depth = 1.0;
        assert_eq!(
            frame_spans(&ink_profile(), screen(), &shallow_sizes, &shallow_state)
                .expect("spans")
                .corner,
            (0.0, 0.0)
        );
        // Closed presence: no box, even with a measured extent.
        let mut closed = state();
        closed.toasts_mut().set_extent(120.0, ms(0));
        closed.toasts_mut().drive(ms(1_000));
        assert_eq!(spans_on(&closed).corner, (0.0, 0.0));
        // The ease drives both axes mid-flight, like the drawer's own.
        let mut s = state();
        s.toasts_mut().show(ms(0));
        s.toasts_mut().set_extent(sizes().toasts_depth, ms(0));
        s.toasts_mut().drive(ms(150));
        let t = s.toasts().eased();
        let opening = spans_on(&s).corner;
        assert!((opening.0 - NOTES_WIDTH * t.sqrt()).abs() < 1e-4);
        assert!((opening.1 - t * sizes().toasts_depth).abs() < 1e-4);
    }

    #[test]
    fn an_open_notifications_drawer_covers_the_toasts_in_the_corner() {
        let mut s = open_settled(Drawer::Notifications);
        s.toasts_mut().show(ms(0));
        s.toasts_mut().set_extent(sizes().toasts_depth, ms(0));
        s.toasts_mut().drive(ms(1_000));
        // The deeper tenant owns the corner: the drawer (200) over the
        // toasts (92).
        assert_eq!(spans_on(&s).corner, (NOTES_WIDTH, 200.0));
        // A DEEPER toast stack grows the corner past the drawer's box —
        // the draw feeds the morphed extent through DrawerSizes, the
        // same seam this test drives by hand.
        let mut deeper = sizes();
        deeper.toasts_depth = 300.0;
        assert_eq!(
            frame_spans(&ink_profile(), screen(), &deeper, &s).expect("spans").corner,
            (NOTES_WIDTH, 300.0)
        );
    }

    #[test]
    fn toast_wakeups_ride_the_state_schedule() {
        let mut s = state();
        assert_eq!(s.next_wakeup(), None);
        s.toasts_mut().show(ms(0));
        assert!(s.next_wakeup().is_some(), "the presence leg arms the drive");
        s.tick(ms(1_000));
        assert_eq!(s.next_wakeup(), None, "settled: no wakeups");
        assert!(s.is_animating() == false);
    }

    #[test]
    fn a_settled_dashboard_matches_the_reference_top_span() {
        let spans = spans_on(&open_settled(Drawer::Dashboard));
        // mid() = (1920 + 60 - 6) / 2 = 987, so the 800 px drawer sits
        // at 587..1387, 446 px deep. Radius 0: the profile's fallback.
        assert_eq!(spans.top.from, 587.0);
        assert_eq!(spans.top.to, 1387.0);
        assert_eq!(spans.top.depth, DASHBOARD_SIZE.1);
        assert_eq!(spans.top.radius, 0.0);
        assert_eq!(spans.corner, (0.0, 0.0), "no notifications, no corner");
    }

    #[test]
    fn settled_notifications_meet_the_reference_corner_math() {
        let spans = spans_on(&open_settled(Drawer::Notifications));
        assert_eq!(spans.corner, (NOTES_WIDTH, 200.0));
        assert_eq!(spans.top, frame::Span::CLOSED, "no dashboard, no top span");
        // The corner's width grows with the square root of its ease.
        let mut s = state();
        s.open_direct(Drawer::Notifications, ms(0));
        s.tick(ms(60)); // a sixth of the open time, eased further along
        let opening = spans_on(&s).corner;
        let n = s.eased_depth(Drawer::Notifications).min(1.0);
        assert!((opening.0 - NOTES_WIDTH * n.sqrt()).abs() < 1e-4);
        assert!((opening.1 - n * 200.0).abs() < 1e-4);
    }

    #[test]
    fn a_settled_session_matches_the_reference_right_span() {
        let spans = spans_on(&open_settled(Drawer::Session));
        assert_eq!(spans.right.from, (1080.0 - SESSION_SIZE.1) / 2.0);
        assert_eq!(spans.right.to, (1080.0 + SESSION_SIZE.1) / 2.0);
        assert_eq!(spans.right.depth, SESSION_SIZE.0);
    }

    #[test]
    fn a_settled_launcher_keeps_its_own_radius_and_reference_span() {
        let spans = spans_on(&open_settled(Drawer::Launcher));
        // mid(683) on the 1974 effective width: 645.5..1328.5.
        assert_eq!(spans.bottom.from, 645.5);
        assert_eq!(spans.bottom.to, 1328.5);
        assert_eq!(spans.bottom.depth, 325.0);
        assert_eq!(spans.bottom_radius, LAUNCHER_RADIUS);
        assert_eq!(spans.bottom.radius, LAUNCHER_RADIUS);
    }

    #[test]
    fn a_disabled_profile_yields_nothing_at_all() {
        let mut off = ink_profile();
        off.enabled = false;
        assert_eq!(frame_spans(&off, screen(), &sizes(), &open_settled(Drawer::Dashboard)), None);
        let mut no_edges = ink_profile();
        no_edges.hot_edges = false;
        assert!(hot_edge_triggers(&no_edges, screen(), &sizes()).is_empty());
    }

    #[test]
    fn hot_edges_map_to_the_reference_zones_in_reference_order() {
        let triggers = hot_edge_triggers(&ink_profile(), screen(), &sizes());
        assert_eq!(triggers.len(), 4);
        // Dashboard: mid(800) on the top edge.
        assert_eq!(triggers[0], EdgeTrigger { edge: frame::Edge::Top, drawer: Drawer::Dashboard, offset: 587, extent: 800 });
        // Notifications: the top-right corner band.
        assert_eq!(triggers[1], EdgeTrigger { edge: frame::Edge::Top, drawer: Drawer::Notifications, offset: (1920 - 372) as u32, extent: 372 });
        // Launcher: mid(683) on the bottom edge.
        assert_eq!(triggers[2], EdgeTrigger { edge: frame::Edge::Bottom, drawer: Drawer::Launcher, offset: 645, extent: 683 });
        // F16 S7: the OSD panel — centered on the right edge, never the
        // session buttons (S7 verbatim).
        assert_eq!(
            triggers[3],
            EdgeTrigger {
                edge: frame::Edge::Right,
                drawer: Drawer::Osd,
                offset: ((1080.0 - OSD_SIZE.1) / 2.0) as u32,
                extent: OSD_SIZE.1 as u32,
            }
        );
        assert!(
            !triggers.iter().any(|trigger| trigger.drawer == Drawer::Session),
            "the session drawer opens only from the rail's power button"
        );
    }

    #[test]
    fn the_dashboard_yields_to_a_mid_switch_notification_corner() {
        // Notifications open, then the dashboard is toggled on: the
        // corner closes while the dashboard opens — the one reachable
        // mid-switch for this pair. On a narrow screen the corner band
        // must stay dashboard-free at every instant of the switch.
        let mut s = state();
        s.open_direct(Drawer::Notifications, ms(0));
        s.tick(ms(1_000));
        s.toggle(Drawer::Dashboard, ms(1_000)); // corner leaving, dashboard entering
        let (w, h) = (900_u32, 600_u32);
        for step in [15_u64, 60, 120, 200] {
            let mut mid = s.clone();
            mid.tick(ms(1_000 + step));
            let spans = frame_spans(&ink_profile(), (w, h), &sizes(), &mid).expect("spans");
            let corner_width = spans.corner.0;
            assert!(corner_width > 0.0, "step {step}: the corner is still leaving");
            assert!(
                spans.top.to <= w as f32 - corner_width + 1e-3,
                "step {step}: dashboard runs into the corner band"
            );
        }
    }

    #[test]
    fn the_session_yields_below_a_showing_notification_corner() {
        let corner = spans_on(&open_settled(Drawer::Notifications)).corner;
        let session = spans_on(&open_settled(Drawer::Session));
        assert!(session.right.from >= corner.1 - 1e-3);
    }

    #[test]
    fn bottom_right_drawers_never_intersect_even_mid_switch() {
        let small = (900_u32, 500_u32);
        // Both toggle orders, sampled across the whole switch: launcher
        // and session boxes may never overlap, whoever is deeper.
        for (first, second) in [(Drawer::Launcher, Drawer::Session), (Drawer::Session, Drawer::Launcher)]
        {
            let mut s = state();
            s.open_direct(first, ms(0));
            s.tick(ms(1_000));
            s.toggle(second, ms(1_000));
            for step in [1_u64, 15, 60, 120, 200, 300, 500] {
                let mut mid = s.clone();
                mid.tick(ms(1_000 + step));
                let spans = frame_spans(&ink_profile(), small, &sizes(), &mid)
                    .expect("spans");
                // Launcher box: bottom.from..to × h-depth..h. Session box:
                // w-right.depth..w × right.from..to.
                let horizontal = spans.bottom.to > small.0 as f32 - spans.right.depth + 1e-3;
                let vertical = spans.right.to > small.1 as f32 - spans.bottom.depth + 1e-3;
                assert!(
                    !(horizontal && vertical),
                    "{first:?}→{second:?} at {step} ms: {spans:?} intersect"
                );
            }
        }
    }

    #[test]
    fn small_outputs_clamp_extents_depths_and_runs() {
        let tiny = (720_u32, 400_u32);
        let spans = frame_spans(&ink_profile(), tiny, &sizes(), &open_settled(Drawer::Dashboard))
            .expect("spans");
        // The 800 px dashboard cannot span past the edge run 60..714;
        // it shrinks, centered, and its depth caps at the height.
        assert!(spans.top.from >= 60.0);
        assert!(spans.top.to <= 714.0);
        assert!(spans.top.depth <= 394.0);
        assert!(spans.top.to > spans.top.from, "a drawer still shows");
        // The session shrinks into the run too.
        let spans = frame_spans(&ink_profile(), tiny, &sizes(), &open_settled(Drawer::Session))
            .expect("spans");
        assert!(spans.right.from >= 6.0);
        assert!(spans.right.to <= 394.0);
        assert!(spans.right.to > spans.right.from);
    }

    #[test]
    fn hot_edge_zones_match_only_inside_their_band_and_run() {
        assert_eq!(DrawerSizes::reference(), sizes(), "the preset is the pinned measured boxes");
        let triggers = hot_edge_triggers(&ink_profile(), screen(), &sizes());
        let (w, h) = screen();
        let (wf, hf) = (w as f32, h as f32);
        assert_eq!(edge_drawer_at(&triggers, screen(), 6, (987.0, 3.0)), Some(Drawer::Dashboard));
        assert_eq!(
            edge_drawer_at(&triggers, screen(), 6, (wf - 100.0, 3.0)),
            Some(Drawer::Notifications),
            "the corner band picks the notification trigger"
        );
        assert_eq!(edge_drawer_at(&triggers, screen(), 6, (987.0, hf - 3.0)), Some(Drawer::Launcher));
        // F16 S7: the right band now peeks the OSD panel.
        assert_eq!(edge_drawer_at(&triggers, screen(), 6, (wf - 3.0, 540.0)), Some(Drawer::Osd));
        assert_eq!(
            edge_drawer_at(&triggers, screen(), 6, (wf - 3.0, hf / 2.0 - OSD_SIZE.1 / 2.0 + 1.0)),
            Some(Drawer::Osd),
            "inside the panel's vertical extent"
        );
        assert_eq!(
            edge_drawer_at(&triggers, screen(), 6, (wf - 3.0, 20.0)),
            None,
            "above the panel's extent the right band opens nothing"
        );
        assert_eq!(edge_drawer_at(&triggers, screen(), 6, (987.0, 20.0)), None, "off the band");
        assert_eq!(edge_drawer_at(&triggers, screen(), 6, (100.0, 3.0)), None, "top band off both runs");
        assert_eq!(edge_drawer_at(&triggers, screen(), 6, (5.0, 540.0)), None, "the rail carries no edge");
    }

    #[test]
    fn drawer_containment_prefers_the_corner_then_the_edge_boxes() {
        let (w, h) = screen();
        let (wf, hf) = (w as f32, h as f32);
        let corner = spans_on(&open_settled(Drawer::Notifications));
        assert_eq!(drawer_at(&corner, screen(), (wf - 10.0, 100.0)), Some(Drawer::Notifications));
        assert_eq!(drawer_at(&corner, screen(), (987.0, 100.0)), None, "top is closed there");
        let session = spans_on(&open_settled(Drawer::Session));
        assert_eq!(drawer_at(&session, screen(), (wf - 10.0, 540.0)), Some(Drawer::Session));
        assert_eq!(drawer_at(&session, screen(), (wf - 90.0, 540.0)), None, "shallower than the box");
        let launcher = spans_on(&open_settled(Drawer::Launcher));
        assert_eq!(drawer_at(&launcher, screen(), (987.0, hf - 10.0)), Some(Drawer::Launcher));
        let dashboard = spans_on(&open_settled(Drawer::Dashboard));
        assert_eq!(drawer_at(&dashboard, screen(), (987.0, 100.0)), Some(Drawer::Dashboard));
        assert_eq!(drawer_at(&dashboard, screen(), (1917.0, 900.0)), None, "plain band, no drawer");
        assert_eq!(drawer_at(&spans_on(&state()), screen(), (987.0, 3.0)), None, "idle contains nothing");
    }

    // -- F15 T7: the controls drawer beside the bar -----------------------

    #[test]
    fn a_settled_controls_drawer_matches_the_reference_left_span() {
        let spans = spans_on(&open_settled(Drawer::Controls));
        // 160 px of level rows centered on the screen height: 460..620.
        // The wall counts from the screen's left edge — rail + BODY.
        assert_eq!(spans.left.from, (1080.0 - sizes().controls_height) / 2.0);
        assert_eq!(spans.left.to, (1080.0 + sizes().controls_height) / 2.0);
        assert_eq!(spans.left.depth, 60.0 + CONTROLS_WIDTH);
        assert_eq!(spans.left.radius, 0.0);
        // The other edges stay closed: drawers are exclusive.
        assert_eq!(spans.top, frame::Span::CLOSED);
        assert_eq!(spans.right, frame::Span::CLOSED);
    }

    #[test]
    fn a_half_open_controls_drawer_grows_from_the_rail_band() {
        let mut s = state();
        s.open_direct(Drawer::Controls, ms(0));
        s.tick(ms(210)); // half the open time, eased past halfway
        let spans = spans_on(&s);
        let eased = CONTROLS_WIDTH * s.eased_depth(Drawer::Controls);
        // The wall is past the rail (the drawer opens beside the bar,
        // never over it) and exactly eased*past it.
        assert!(spans.left.depth > 60.0 + 1.0);
        assert!((spans.left.depth - (60.0 + eased)).abs() < 1e-3);
    }

    #[test]
    fn the_top_and_bottom_notches_clip_before_a_showing_controls_wall() {
        // On a small screen the clamped dashboard's box would reach the
        // controls wall: mid-switch, the top and bottom boxes start at
        // the wall (or close), so the hole polygons never overlap.
        let small = (720_u32, 600_u32);
        let mut s = state();
        s.open_direct(Drawer::Controls, ms(0));
        s.tick(ms(1_000)); // controls settled open
        s.toggle(Drawer::Dashboard, ms(1_000)); // controls leaving, dashboard entering
        for step in [15_u64, 60, 120, 200] {
            let mut mid = s.clone();
            mid.tick(ms(1_000 + step));
            let spans = frame_spans(&ink_profile(), small, &sizes(), &mid).expect("spans");
            if spans.left != frame::Span::CLOSED {
                assert!(
                    spans.top == frame::Span::CLOSED || spans.top.from >= spans.left.depth - 1e-3,
                    "step {step}: the top box runs into the controls wall"
                );
                assert!(
                    spans.bottom == frame::Span::CLOSED
                        || spans.bottom.from >= spans.left.depth - 1e-3,
                    "step {step}: the bottom box runs into the controls wall"
                );
            }
        }
    }

    #[test]
    fn drawer_containment_covers_the_controls_box() {
        let spans = spans_on(&open_settled(Drawer::Controls));
        assert_eq!(drawer_at(&spans, screen(), (200.0, 540.0)), Some(Drawer::Controls));
        assert_eq!(drawer_at(&spans, screen(), (500.0, 540.0)), None, "past the wall");
        assert_eq!(drawer_at(&spans, screen(), (200.0, 100.0)), None, "off the extent");
    }

    #[test]
    fn a_motion_reload_adopts_new_timings_and_preserves_active_state() {
        let mut s = DrawerState::new(MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 });
        s.open_direct(Drawer::Dashboard, ms(0));
        s.tick(ms(100)); // mid-flight under the old pace
        s.reload_motion(MotionConfig { open_ms: 100, close_ms: 50, leave_ms: 30 });
        // State survived the reload verbatim: still open, same leg.
        assert!(s.is_open(Drawer::Dashboard));
        close_to(s.progress(Drawer::Dashboard), 100.0 / 420.0);
        // The in-flight leg keeps its recorded duration to completion.
        s.tick(ms(420));
        close_to(s.progress(Drawer::Dashboard), 1.0);
        // The next transition runs at the NEW pace.
        s.toggle(Drawer::Dashboard, ms(420));
        s.tick(ms(470));
        close_to(s.progress(Drawer::Dashboard), 0.0);
        assert_eq!(s.next_wakeup(), None);
        // A fresh peek arms a wakeup over the new open_ms…
        s.edge_enter(Drawer::Session, ms(500));
        assert_eq!(s.next_wakeup(), Some(ms(600)));
        s.tick(ms(600));
        // …and the peek grace re-arms over the new leave_ms.
        s.set_hover(Drawer::Session, true, ms(600));
        s.set_hover(Drawer::Session, false, ms(610));
        assert_eq!(s.next_wakeup(), Some(ms(640)));
    }

    #[test]
    fn bridged_spans_drive_actual_frame_plans_and_an_idle_plan_is_untouched() {        let idle_geometry = FrameGeometry::from_config(&ink_profile(), 1920, 1080)
            .expect("enabled profile");
        let mut open_geometry = FrameGeometry::from_config(&ink_profile(), 1920, 1080)
            .expect("enabled profile");
        let spans = spans_on(&open_settled(Drawer::Session));
        open_geometry.top = spans.top;
        open_geometry.right = spans.right;
        open_geometry.bottom = spans.bottom;
        // Idle: the bridge adds nothing, so the plans are identical.
        let idle = idle_geometry.plan();
        let idle_bridge = {
            let mut g = FrameGeometry::from_config(&ink_profile(), 1920, 1080).expect("enabled");
            let closed = spans_on(&state());
            g.top = closed.top;
            g.right = closed.right;
            g.bottom = closed.bottom;
            g.plan()
        };
        assert_eq!(idle, idle_bridge, "an idle bridge adds no strips");
        // Open: the right strip's buffer and input carry the drawer.
        let open = open_geometry.plan();
        assert!(open.right.buffer.width > idle.right.buffer.width, "session deepens the right strip");
        assert!(
            open.right.input.iter().any(|rect| {
                rect.y >= spans.right.from as i32 - 1 && rect.height > 0
            }),
            "the session notch lands in the right strip's input"
        );
        // And the hole gains the session notch (its four corners).
        let idle_hole = idle_geometry.hole().len();
        assert_eq!(open_geometry.hole().len(), idle_hole + 4);
    }

    // -- F16 T3: the rail popouts -----------------------------------------

    use crate::audio::Device;
    use crate::desktop::popout::{Popout, PopoutState};

    fn audio_popout() -> Popout {
        Popout::Audio { device: Device::Output }
    }

    fn focused() -> DrawerState {
        let mut s = state();
        s.focus_popout(audio_popout(), 540.0, ms(0));
        s.tick(ms(1_000)); // settled open
        s
    }

    #[test]
    fn focusing_a_rail_item_opens_the_popout_inside_the_drawer_state() {
        let mut s = state();
        s.focus_popout(audio_popout(), 540.0, ms(0));
        assert_eq!(s.popout().current(), Some(&audio_popout()));
        assert_eq!(s.next_wakeup(), Some(ms(420)), "the pace timer covers the popout");
        s.tick(ms(210));
        assert!(s.is_animating(), "the popout leg is a paced animation");
        s.tick(ms(420));
        assert!(!s.is_animating());
        // Hovered and settled: the whole state is quiet — zero wakeups.
        s.popout_hover(true, ms(420));
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn a_modal_drawer_refuses_popout_focus_and_direct_opens_close_it() {
        let mut s = state();
        s.focus_popout(audio_popout(), 540.0, ms(0));
        s.tick(ms(1_000));
        // A modal drawer holds the screen: popouts refuse to open…
        s.open_direct(Drawer::Session, ms(1_000));
        assert!(s.is_modal());
        s.focus_popout(Popout::ActiveWindow, 300.0, ms(1_100));
        assert_ne!(s.popout().current(), Some(&Popout::ActiveWindow), "modal suppresses focus");
        // …and the direct open closed the already-open one (close_all):
        // the box closes through its close leg.
        assert_eq!(s.popout().next_wakeup(), Some(ms(1_000 + 240)));
        s.tick(ms(1_000 + 240));
        close_to(s.popout().eased(), 0.0);
        assert!(!s.popout().showing());
    }

    #[test]
    fn a_modal_drawer_refuses_popout_keep_too() {
        // S9: a re-assert (`keep`) re-opens a closed or closing popout
        // now — so it must refuse under a modal drawer exactly like
        // `focus` does, or hovering the rail would lift the box back
        // over the open drawer.
        let mut s = focused();
        s.blank_popout_rail(ms(1_000));
        s.tick(ms(1_220));
        s.expire_due_leave(ms(1_220));
        s.tick(ms(1_460)); // fully closed, identity kept
        assert!(!s.popout().showing());
        s.open_direct(Drawer::Session, ms(1_500));
        assert!(s.is_modal());
        s.keep_popout(540.0, ms(1_600));
        s.tick(ms(2_020));
        assert!(!s.popout().showing(), "a modal drawer keeps the popout shut");
    }

    #[test]
    fn an_announced_osd_closes_the_popout_too() {
        let mut s = focused();
        s.announce(Drawer::Osd, 2_000, ms(1_000));
        assert_eq!(
            s.popout().next_wakeup(),
            Some(ms(1_000 + 240)),
            "the OSD announce is a close_all: the popout closes"
        );
        s.tick(ms(1_240));
        assert!(!s.popout().showing());
    }

    #[test]
    fn the_popout_rides_the_grace_and_pace_paths() {
        let mut s = focused();
        s.blank_popout_rail(ms(1_000));
        assert_eq!(s.next_wakeup(), Some(ms(1_220)), "the shared leave grace");
        s.tick(ms(1_219));
        s.expire_due_leave(ms(1_219));
        assert!(s.popout().showing(), "the drawers' expiry fires the popout's too");
        s.expire_due_leave(ms(1_220));
        s.tick(ms(1_220 + 240));
        close_to(s.popout().eased(), 0.0);
    }

    #[test]
    fn a_popout_reload_preserves_state_and_adopts_timings() {
        let mut s = focused();
        s.reload_motion(MotionConfig { open_ms: 100, close_ms: 50, leave_ms: 30 });
        assert!(s.popout().showing(), "reload preserves the open popout");
        s.popout_hover(false, ms(1_000));
        assert_eq!(s.next_wakeup(), Some(ms(1_030)), "the new leave_ms");
    }

    fn spans_with_popout(state: &DrawerState, screen: (u32, u32)) -> DrawerSpans {
        frame_spans(&ink_profile(), screen, &sizes(), state).expect("enabled profile spans")
    }

    #[test]
    fn a_hide_reasserted_every_draw_retires_on_schedule() {
        // S27: the wiring calls hide() on EVERY draw while the model rows
        // are empty (and show()/set_extent() while they are not). A
        // re-arm used to reset the leg's `start` per tick, `elapsed`
        // never reached the duration, and the corner crawled closed at
        // the bezier-drift rate for seconds (measured: the presence
        // ease fell 0.99 -> 0.23 over 3 idle seconds while the frame
        // replanned, resized and pool-swapped per tick). The same-target
        // re-assert must keep the in-flight leg so it retires on time.
        let mut s = state();
        s.toasts_mut().show(ms(0));
        s.toasts_mut().set_extent(190.0, ms(0));
        s.tick(ms(1_000));
        assert!(s.toasts().showing(), "the stack is open");
        assert!(!s.toasts().is_animating(), "settled open");
        let mut t = 1_000;
        while s.toasts().showing() {
            s.toasts_mut().hide(ms(t)); // every draw, while the rows stay empty
            s.tick(ms(t + 16));
            t += 16;
            assert!(
                t < 1_000 + 600,
                "the hide leg never retired (t={t}, eased={:.3})",
                s.toasts().eased()
            );
        }
        assert!(!s.toasts().is_animating(), "settled closed");
        assert_eq!(s.toasts().eased(), 0.0);
    }

    #[test]
    fn an_extent_morph_reasserted_per_draw_settles_at_its_target() {
        // S27: after a toast row expires, every draw re-asserts the SAME
        // measured depth. The morph leg must retire on schedule instead
        // of restarting per tick.
        let mut s = state();
        s.toasts_mut().show(ms(0));
        s.toasts_mut().set_extent(190.0, ms(0));
        s.tick(ms(1_000));
        s.toasts_mut().set_extent(92.0, ms(1_000));
        let mut t = 1_000;
        while s.toasts().is_animating() {
            s.toasts_mut().set_extent(92.0, ms(t)); // every draw
            s.tick(ms(t + 16));
            t += 16;
            assert!(t < 1_000 + 800, "the extent morph never retired (t={t})");
        }
        assert_eq!(s.toasts().extent_or(0.0), 92.0);
    }

    #[test]
    fn a_popout_height_morph_reasserted_per_draw_settles() {
        // S27: the draw re-measures the popout page every sweep and
        // re-asserts the box height. A same-target re-assert must not
        // restart the in-flight morph.
        let mut s = state();
        s.focus_popout(audio_popout(), 540.0, ms(0));
        s.tick(ms(1_000));
        assert!(s.popout().eased() > 0.99, "the box is open");
        s.set_popout_extent(120.0, ms(1_000));
        let mut t = 1_000;
        while s.popout().is_animating() {
            s.set_popout_extent(120.0, ms(t)); // every draw
            s.tick(ms(t + 16));
            t += 16;
            assert!(t < 1_000 + 1_200, "the height morph never retired (t={t})");
        }
        assert_eq!(s.popout().height_or(0.0), 120.0);
    }

    #[test]
    fn the_union_geometry_holds_stable_across_an_open_leg() {
        // S27: while the popout's open leg animates, the frame's geometry
        // spans (shown ∪ settled targets) must be IDENTICAL at every
        // instant — that stability is what sizes the strip surfaces once
        // at arm and once at settle instead of resizing (a configure
        // round-trip, a fresh shm pool, a placement re-assert) per frame.
        let quarter_state = {
            let mut s = state();
            s.focus_popout(audio_popout(), 540.0, ms(0));
            s.tick(ms(105)); // a quarter open
            s
        };
        let three_quarters_state = {
            let mut s = state();
            s.focus_popout(audio_popout(), 540.0, ms(0));
            s.tick(ms(315)); // three quarters open
            s
        };
        let settled_state = {
            let mut s = state();
            s.focus_popout(audio_popout(), 540.0, ms(0));
            s.tick(ms(1_000)); // settled open
            s
        };
        let shown_quarter = spans_with_popout(&quarter_state, screen());
        let shown_three_quarters = spans_with_popout(&three_quarters_state, screen());
        assert_ne!(shown_quarter, shown_three_quarters, "the shown spans move");
        let union_quarter = shown_quarter
            .union(&spans_with_popout(&quarter_state.snapped_to_targets(), screen()));
        let union_three_quarters = shown_three_quarters
            .union(&spans_with_popout(&three_quarters_state.snapped_to_targets(), screen()));
        let settled = spans_with_popout(&settled_state, screen());
        assert_eq!(
            union_quarter, union_three_quarters,
            "the union geometry must not move mid-leg"
        );
        assert_eq!(
            union_quarter, settled,
            "the union at arm equals the settled-open frame's geometry"
        );
    }

    #[test]
    fn a_snap_jumps_every_leg_to_its_target_and_retires_it() {
        let mut s = state();
        s.focus_popout(audio_popout(), 540.0, ms(0));
        s.tick(ms(105)); // mid-leg
        assert!(s.is_animating(), "the leg is in flight");
        let settled = s.snapped_to_targets();
        assert!(!settled.is_animating(), "the snap retires the legs");
        assert_eq!(settled.popout.eased(), 1.0, "the box settles open");
        let mut full = s.clone();
        full.tick(ms(1_000));
        assert_eq!(
            spans_with_popout(&settled, screen()),
            spans_with_popout(&full, screen()),
            "the snapped spans equal the fully-driven state's"
        );
        // The live state stays untouched (the snap runs on a clone).
        assert!(s.is_animating(), "the live leg still flies");
    }

    #[test]
    fn the_popout_span_hangs_off_the_rail_centered_on_its_item() {
        let spans = spans_with_popout(&focused(), screen());
        assert!(spans.popout != frame::Span::CLOSED, "the box shows");
        // Attached to the rail: the wall counts from the screen's left
        // edge — rail + the full popout width.
        assert_eq!(spans.popout.depth, 60.0 + popout_width());
        // Centered on the focused item's center (540), full extent.
        let center = (spans.popout.from + spans.popout.to) / 2.0;
        assert!((center - 540.0).abs() < 0.5);
        assert_eq!(spans.popout.to - spans.popout.from, popout_height());
        // The controls drawer stays shut: one left box at a time.
        assert_eq!(spans.left, frame::Span::CLOSED);
    }

    #[test]
    fn the_popout_clamps_near_the_bottom_of_a_720px_screen() {
        // A tray chip near the bottom: its centered box must clamp into
        // the edge's run instead of running off the screen, and it KEEPS
        // its full extent (the reference shifts the box, it never
        // squashes it).
        let mut s = state();
        s.focus_popout(Popout::TrayMenu { key: "nm".into() }, 660.0, ms(0));
        s.tick(ms(1_000));
        let spans = spans_with_popout(&s, (1280, 720));
        assert!(spans.popout != frame::Span::CLOSED);
        assert!(spans.popout.from >= 6.0 && spans.popout.to <= 714.0);
        assert_eq!(
            spans.popout.to - spans.popout.from,
            popout_height(),
            "the clamped box keeps its full height"
        );
        assert_eq!(spans.popout.to, 714.0, "pushed up to the screen edge");
        let center = (spans.popout.from + spans.popout.to) / 2.0;
        assert!(center < 660.0, "clamped toward the screen's center: {center}");
        // The same rule at the top: pushed down, never cut off.
        let mut s = state();
        s.focus_popout(Popout::TrayMenu { key: "nm".into() }, 20.0, ms(0));
        s.tick(ms(1_000));
        let spans = spans_with_popout(&s, (1280, 720));
        assert_eq!(spans.popout.from, 6.0);
        assert_eq!(spans.popout.to - spans.popout.from, popout_height());
    }

    #[test]
    fn a_not_ready_popout_shows_no_box_until_its_content_arrives() {
        let mut s = state();
        s.focus_popout(Popout::TrayMenu { key: "updater".into() }, 540.0, ms(0));
        s.set_popout_ready(false, ms(0));
        s.tick(ms(1_000));
        assert_eq!(
            spans_with_popout(&s, screen()).popout,
            frame::Span::CLOSED,
            "no empty paper box while the menu loads"
        );
        s.set_popout_ready(true, ms(1_000));
        s.tick(ms(2_000));
        assert!(spans_with_popout(&s, screen()).popout != frame::Span::CLOSED);
    }

    #[test]
    fn a_showing_controls_drawer_suppresses_the_popout_span() {
        // Controls (modal) wins the left edge; the popout's own state is
        // closed anyway (the modal refusal), but the geometry rule is
        // pinned independently: one left box at every instant.
        let spans = spans_on(&open_settled(Drawer::Controls));
        assert!(spans.left != frame::Span::CLOSED);
        assert_eq!(spans.popout, frame::Span::CLOSED);
    }

    #[test]
    fn the_popout_box_lands_in_the_left_plans_geometry() {
        let idle_geometry = FrameGeometry::from_config(&ink_profile(), 1920, 1080)
            .expect("enabled profile");
        let mut open_geometry = FrameGeometry::from_config(&ink_profile(), 1920, 1080)
            .expect("enabled profile");
        let spans = spans_with_popout(&focused(), screen());
        open_geometry.popout = spans.popout;
        // Idle: identical plans (the bridge adds nothing when closed).
        let mut closed_geometry = idle_geometry.clone();
        closed_geometry.popout = spans_on(&state()).popout;
        assert_eq!(idle_geometry.plan(), closed_geometry.plan());
        // Open: the left strip widens over the box and its input carries it.
        let open = open_geometry.plan();
        let idle = idle_geometry.plan();
        assert!(open.left.buffer.width > idle.left.buffer.width, "the box deepens the left strip");
        assert!(
            open.left.input.iter().any(|rect| {
                rect.y >= spans.popout.from as i32 - 1
                    && rect.y + rect.height as i32 <= spans.popout.to as i32 + 1
                    && rect.width > (60 - 6) as u32
            }),
            "the popout box lands in the left strip's input: {:?}",
            open.left.input
        );
        // And the hole gains the notch (its four corners).
        assert_eq!(open_geometry.hole().len(), idle_geometry.hole().len() + 4);
    }

    #[test]
    fn a_one_pixel_configure_screen_never_panics_the_popout_span() {
        // A degenerate working screen (one pixel tall) must never panic
        // the popout's centered clamp (the live crash: min 6, max -5 on a
        // 6 px border). S27 refuses drawer-squeezed configure folds, so
        // the fold no longer ratchets the screen down to one pixel — the
        // clamp guard stays as a belt against any other path that hands
        // the spans a degenerate screen.
        let screen = (1680u32, 1u32);
        let spans = spans_with_popout(&focused(), screen);
        assert_eq!(
            spans.popout,
            frame::Span::CLOSED,
            "nothing fits a one-pixel screen"
        );
    }

    /// Every visible span stays a real, ordered box inside the screen and
    /// every depth stays finite and non-negative.
    fn assert_spans_sane(spans: &DrawerSpans, screen: (u32, u32)) {
        let edge = screen.0.max(screen.1) as f32 + 0.5;
        for (name, span) in [
            ("top", spans.top),
            ("corner", frame::Span { from: 0.0, to: spans.corner.0, depth: spans.corner.1, radius: 0.0 }),
            ("right", spans.right),
            ("bottom", spans.bottom),
            ("left", spans.left),
            ("osd", spans.osd),
            ("popout", spans.popout),
        ] {
            assert!(span.from.is_finite() && span.to.is_finite(), "{name} finite: {span:?}");
            assert!(span.depth.is_finite() && span.depth >= 0.0, "{name} depth: {span:?}");
            if span != frame::Span::CLOSED {
                assert!(span.from <= span.to, "{name} ordered: {span:?}");
                assert!(span.from >= 0.0 && span.to <= edge, "{name} inside {screen:?}: {span:?}");
            }
        }
    }

    #[test]
    fn clamp_ordered_keeps_valid_bounds_and_survives_degenerate_ones() {
        assert_eq!(clamp_ordered(10.0, 0.0, 5.0, 0.0), 5.0);
        assert_eq!(clamp_ordered(2.0, 0.0, 5.0, 0.0), 2.0);
        // An inverted run (a screen shorter than the frame border) and a
        // NaN bound fall back instead of panicking.
        assert_eq!(clamp_ordered(2.0, 6.0, -5.0, 0.5), 0.5);
        assert_eq!(clamp_ordered(2.0, f32::NAN, 5.0, 0.5), 0.5);
        assert_eq!(clamp_ordered(2.0, 0.0, f32::NAN, 0.5), 0.5);
    }

    #[test]
    fn every_drawer_and_popout_survives_open_switch_and_close_frame_by_frame() {
        // The two live outputs: a 16 ms frame at a time through every
        // drawer's and every popout page's open, switch and close, plus an
        // empty tray menu and a zero-height page. Geometry is read every
        // frame, exactly like the shell's draw loop.
        for screen in [(1680, 1050), (1440, 900)] {
            let mut t = 0u64;
            for drawer in Drawer::ALL {
                let mut s = state();
                let mut frame = |s: &mut DrawerState, t: &mut u64| {
                    *t += 16;
                    s.tick(ms(*t));
                    assert_spans_sane(&spans_with_popout(s, screen), screen);
                };
                s.open_direct(drawer, ms(t));
                for _ in 0..64 {
                    frame(&mut s, &mut t);
                }
                // A switch while open: close_all then the other drawer.
                let other = Drawer::ALL[(drawer.index() + 1) % Drawer::ALL.len()];
                s.open_direct(other, ms(t));
                for _ in 0..64 {
                    frame(&mut s, &mut t);
                }
                s.close_direct(other, ms(t));
                for _ in 0..64 {
                    frame(&mut s, &mut t);
                }
            }
            let pages = [
                audio_popout(),
                Popout::Audio { device: Device::Mic },
                Popout::ActiveWindow,
                Popout::TrayMenu { key: "nm".into() },
            ];
            for (index, page) in pages.iter().enumerate() {
                let mut s = state();
                let mut frame = |s: &mut DrawerState, t: &mut u64| {
                    *t += 16;
                    s.tick(ms(*t));
                    assert_spans_sane(&spans_with_popout(s, screen), screen);
                };
                s.focus_popout(page.clone(), 540.0, ms(t));
                // Very short content: the box may be zero high mid-open.
                s.set_popout_extent(0.0, ms(t));
                for _ in 0..64 {
                    frame(&mut s, &mut t);
                }
                if matches!(page, Popout::TrayMenu { .. }) {
                    // An empty tray menu waits for its layout: no box, no
                    // panic, and a late answer still opens it.
                    s.set_popout_ready(false, ms(t));
                    for _ in 0..32 {
                        frame(&mut s, &mut t);
                    }
                    s.set_popout_ready(true, ms(t));
                    for _ in 0..32 {
                        frame(&mut s, &mut t);
                    }
                }
                // Switch to the next page mid-life.
                let next = &pages[(index + 1) % pages.len()];
                s.focus_popout(next.clone(), 300.0, ms(t));
                for _ in 0..64 {
                    frame(&mut s, &mut t);
                }
                s.close_popout(ms(t));
                for _ in 0..64 {
                    frame(&mut s, &mut t);
                }
            }
        }
    }
}
