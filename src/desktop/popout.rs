//! F16 T3 (S1): the framed desktop's rail popouts — pure per-output state.
//!
//! The reference `popouts/Wrapper.qml` keeps ONE popout open at a time,
//! attached to the bar and vertically centered on the hovered item
//! (`currentCenter`, clamped by the panels), and `Interactions.qml`
//! closes it only once the pointer is on neither the bar nor the panel —
//! the ordinary leave grace keeps it alive while the pointer crosses
//! between them. This module is that state as an ordinary struct: which
//! popout the box holds, how far it has animated out of the rail, the
//! rail item center it hangs from, and the armed grace. Like
//! [`crate::desktop::drawer::DrawerState`] it owns no timers: it reports
//! the single next instant it must be driven, so an idle or settled
//! popout costs zero wakeups.
//!
//! Ownership lives inside [`crate::desktop::drawer::DrawerState`] (field
//! `popout`): a modal drawer suppresses popouts (focus refuses), and
//! every `close_all` (direct opens, hot-edge peeks, the OSD announce)
//! closes the popout with the rest — the popout and the other drawers
//! never fight over an edge.

use std::time::Duration;

use crate::audio::Device;
use crate::desktop::{drawer, MotionConfig};

/// Which popout the rail's hovered item opens (the reference's
/// `currentName`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Popout {
    /// The audio popout opened by the speaker or mic: the device lists,
    /// the volume title and the live slider. The device only decides
    /// identity (speaker → mic switches, the box re-centers); the page
    /// shows both sections either way, like the reference AudioPopout.
    Audio { device: Device },
    /// The active window's icon, full title and app id. A rail showing
    /// "Desktop" opens nothing.
    ActiveWindow,
    /// A tray item's DBusMenu; items without a menu never open one.
    TrayMenu { key: String },
    /// A tray item WITHOUT a DBusMenu (F17 T6 S6): the hover tip shows
    /// the item's SNI Title, so every tray icon answers a hover the way
    /// its menu-carrying siblings do.
    TrayTip { key: String },
    /// The power panel (F18 T1, S2/S3): the battery line over the
    /// profile radio rows. The battery and power-profile slots share
    /// one box (the audio popout's device-switch rule: either slot
    /// opens the same panel; it draws whatever state exists).
    Power,
    /// The Wi-Fi panel (F18 T2, S4): the radio switch over the
    /// deduplicated network rows; a secured unsaved row opens the
    /// password entry (the panel pins while typing).
    Wifi,
    /// The Bluetooth panel (F18 T3, S5): the radio switch over the
    /// device rows; a row pairs, connects or disconnects (the row
    /// decision's own rule).
    Bluetooth,
}

/// One in-flight depth animation (drawer.rs `Leg`, mirrored: the box
/// grows out of the rail at the same configured open/close pace).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leg {
    from: f32,
    to: f32,
    start: Duration,
    duration: Duration,
}

/// The content cross-fade's pace (the reference `Anim.DefaultEffects`
/// duration): a switched page fades in over this while the outgoing one
/// fades out. Independent of the drawer motion, exactly like the
/// reference's effects tokens.
const CROSSFADE_MS: u64 = 200;

/// Per-output popout state: which popout the box holds, how far it has
/// animated, the rail item center it hangs from, the box hover, and the
/// pending leave grace.
#[derive(Clone, Debug, PartialEq)]
pub struct PopoutState {
    /// A menu identity `(service, object path)` whose DBusMenu answered
    /// EMPTY (F17 T11 S14: the live Cachy-Update applet exports
    /// `Menu=/MenuBar` whose layout is permanently empty). The rail decision
    /// folds it into `tray_hover_has_menu`, so the item's hover routes the
    /// title tip from then on instead of a fetch that can never fill a box.
    tray_menu_empty: Option<(String, String)>,
    motion: MotionConfig,
    current: Option<Popout>,
    progress: f32,
    hovered: bool,
    leave: Option<Duration>,
    leg: Option<Leg>,
    /// The box center (output-space y), animated toward the hovered item.
    center: f32,
    center_leg: Option<Leg>,
    /// The box height, morphed between pages (`None` = never measured, the
    /// frame falls back to its measured size).
    height: Option<f32>,
    height_leg: Option<Leg>,
    /// The last measured page height (a reopen reuses it until the next
    /// draw measures the new page).
    page_height: f32,
    /// The content cross-fade: 1 settled, 0 just switched.
    fade: f32,
    fade_leg: Option<Leg>,
    /// Whether the current page has renderable content. A tray menu waits
    /// for its DBusMenu layout: until then the box is suppressed so it can
    /// never show an empty paper rectangle.
    ready: bool,
    /// The open target (a close retargets the height toward zero too).
    target_open: bool,
    /// F18 T2 (S4): the keyboard-entry pin. While the Wi-Fi panel's
    /// password entry is open the box must NOT close on a pointer
    /// leave — the user is typing; the pointer may wander anywhere.
    /// Set by the wiring when the entry opens, cleared on close,
    /// dismiss and entry end.
    pinned: bool,
}

impl PopoutState {
    /// Smallest depth the reference treats as "showing" — the drawers'
    /// own threshold, so the frame's half-pixel rules hold for the
    /// popout's box too.
    const EPSILON: f32 = 1e-3;

    /// A fresh, idle, closed state for one output.
    pub fn new(motion: MotionConfig) -> Self {
        Self {
            tray_menu_empty: None,
            motion,
            current: None,
            progress: 0.0,
            hovered: false,
            leave: None,
            leg: None,
            center: 0.0,
            center_leg: None,
            height: None,
            height_leg: None,
            page_height: 0.0,
            fade: 1.0,
            fade_leg: None,
            ready: true,
            target_open: false,
            pinned: false,
        }
    }

    // -- Queries ---------------------------------------------------------

    /// The popout the box currently holds (including one still closing).
    pub fn current(&self) -> Option<&Popout> {
        self.current.as_ref()
    }

    /// The rail item center (output-space y) the box hangs from, at its
    /// animated position (a switch slides from the current value, never
    /// jumping).
    pub fn center(&self) -> f32 {
        eased_scalar(self.center, self.center_leg)
    }

    /// The animated box height, or `fallback` before the first page was
    /// measured.
    pub fn height_or(&self, fallback: f32) -> f32 {
        self.height.map_or(fallback, |height| eased_scalar(height, self.height_leg))
    }

    /// The content cross-fade fraction: 1 settled, 0 just switched.
    pub fn fade(&self) -> f32 {
        eased_scalar(self.fade, self.fade_leg)
    }

    /// Whether the current page has renderable content (a tray menu waits
    /// for its layout).
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// Records the menu identity that just answered EMPTY. A fact about
    /// the ITEM's menu, not about the box: `dismiss` and the leave-expiry
    /// never unlearn it (the menu stays empty; a re-registered identity
    /// simply no longer matches).
    pub fn note_tray_menu_empty(&mut self, service: &str, path: &str) {
        self.tray_menu_empty = Some((service.to_string(), path.to_string()));
    }

    /// The stored known-empty identity, borrowed for the rail decision
    /// (`main.rs` `desktop_popout_motion` folds it through
    /// `tray_hover_has_menu`).
    pub fn tray_menu_known_empty_state(&self) -> Option<(&str, &str)> {
        self.tray_menu_empty
            .as_ref()
            .map(|(service, path)| (service.as_str(), path.as_str()))
    }

    /// Whether the pointer hovers the box.
    pub fn hovered(&self) -> bool {
        self.hovered
    }

    /// Jumps every animated value to its leg's target and retires the
    /// legs (S27): the frame's geometry union needs the SETTLED-OPEN
    /// extents at the instant an animation arms, without disturbing the
    /// live state — this runs on a clone. A snap touches no decision
    /// state (current, ready, routing memory stay as they are).
    pub(crate) fn snap_to_target(&mut self) {
        if let Some(leg) = self.leg.take() {
            self.progress = leg.to;
        }
        if let Some(leg) = self.center_leg.take() {
            self.center = leg.to;
        }
        if let Some(leg) = self.height_leg.take() {
            self.height = Some(leg.to);
        }
        if let Some(leg) = self.fade_leg.take() {
            self.fade = leg.to;
        }
    }

    /// Whether the popout's box occupies pixels (`progress > epsilon` —
    /// the
    /// frame's half-pixel rules make anything below invisible anyway).
    pub fn showing(&self) -> bool {
        self.progress > Self::EPSILON
    }

    /// Whether anything can still move or show: the box showing or an
    /// open leg in flight. Guards the grace: nothing open arms nothing.
    pub fn active(&self) -> bool {
        self.showing() || self.leg.is_some_and(|leg| leg.to > Self::EPSILON)
    }

    /// Whether the page still wants its backing content: open, opening,
    /// or waiting for a not-ready answer. A closed popout keeps its
    /// identity for reopen but no longer owns the tray menu watch.
    pub fn wants_content(&self) -> bool {
        self.target_open || self.active() || (!self.ready && self.current.is_some())
    }

    /// The box's eased depth in `0.0..=1.0` — the drawers' own rule: the
    /// active leg's timeline through the pinned OPEN/CLOSE curve,
    /// settled targets exact.
    pub fn eased(&self) -> f32 {
        match self.leg {
            Some(leg) if leg.to != leg.from => {
                let q = ((self.progress - leg.from) / (leg.to - leg.from)).clamp(0.0, 1.0);
                leg.from + (leg.to - leg.from) * drawer::eased(q, leg.to > leg.from)
            }
            _ => self.progress,
        }
    }

    /// The next instant this state must be driven: the earliest
    /// animation-frame deadline or armed grace deadline. `None` means
    /// settled — driving this state would be a wasted wakeup.
    pub fn next_wakeup(&self) -> Option<Duration> {
        let mut earliest: Option<Duration> = None;
        for leg in [self.leg, self.center_leg, self.height_leg, self.fade_leg].into_iter().flatten() {
            let at = leg.start + leg.duration;
            if earliest.is_none_or(|current| at < current) {
                earliest = Some(at);
            }
        }
        if let Some(at) = self.leave {
            if earliest.is_none_or(|current| at < current) {
                earliest = Some(at);
            }
        }
        earliest
    }

    // -- Events ----------------------------------------------------------

    /// Whether the box is pinned against pointer-leave closes (the
    /// Wi-Fi password entry's keyboard rule).
    pub fn pinned(&self) -> bool {
        self.pinned
    }

    /// F18 T2 (S4): pins the box against every pointer-leave close
    /// (the password entry's keyboard rule: the user is typing and the
    /// pointer may leave — the panel stays). `false` releases the pin;
    /// the ordinary leave grace arms again from the next leave.
    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
        if pinned {
            // Typing started: an armed grace would close the box under
            // the keyboard.
            self.leave = None;
        }
    }

    /// The pointer moved onto a rail item whose popout is `popout` (the
    /// reference's `checkPopout` setting `currentName`): a different
    /// popout switches the box in place (the animation continues from
    /// its current depth, the content and the center change at once);
    /// the same popout refreshes the center and cancels an armed grace
    /// — and, S9, re-opens the box when the grace already closed it
    /// (the identity survives the close exactly for this reopen).
    /// Refusal is the caller's job (a modal drawer suppresses
    /// popouts), so the event stays honest here.
    pub fn focus(&mut self, popout: Popout, center: f32, now: Duration) {
        let was_active = self.active();
        self.leave = None;
        if self.current.as_ref() != Some(&popout) {
            self.current = Some(popout);
            // A different page is ready by default; the wiring marks a
            // tray menu not-ready while its layout loads.
            self.ready = true;
            // A box already opening (or open) keeps its leg: hopping
            // between rail items switches the content and the center,
            // never restarts the growth. A closing box reverses from
            // its live depth.
            let opening =
                self.leg.map_or(self.progress >= 1.0 - Self::EPSILON, |leg| leg.to > Self::EPSILON);
            if !opening {
                self.set_target(true, now);
            }
            // The content cross-fade (only when a box already showed):
            // the new page fades in while the outgoing one (kept by the
            // renderer) fades out.
            if was_active {
                self.fade = 0.0;
                self.fade_leg = Some(Leg {
                    from: 0.0,
                    to: 1.0,
                    start: now,
                    duration: Duration::from_millis(CROSSFADE_MS),
                });
            }
        } else if !self.target_open {
            // S9: the same popout, closed or closing (the leave grace
            // already fired): re-open from the live depth instead of
            // leaving the box shut under a resting hover.
            self.set_target(true, now);
        }
        self.retarget_center(center, now, was_active);
    }

    /// The pointer is back on the rail item of the CURRENT popout (the
    /// crossing-out-and-back): the armed grace cancels and the center
    /// refreshes — the box follows its item. S9: a close already under
    /// way (or finished) reverses from its live depth instead, so the
    /// returning pointer never watches the box shut beneath it.
    pub fn keep(&mut self, center: f32, now: Duration) {
        if self.current.is_some() {
            let was_active = self.active();
            self.leave = None;
            if !self.target_open {
                self.set_target(true, now);
            }
            self.retarget_center(center, now, was_active);
        }
    }

    /// The pointer moved onto the rail with no popout under it (an item
    /// without a popout, or blank rail): arms the leave grace so the
    /// pointer can still cross into the box, closing the popout only
    /// when the grace expires. A closed popout arms nothing.
    pub fn blank_rail(&mut self, now: Duration) {
        self.arm_leave(now);
    }

    /// The pointer entered or left the box: entering cancels the grace,
    /// leaving a still-open popout arms it.
    pub fn set_hover(&mut self, hovering: bool, now: Duration) {
        self.hovered = hovering;
        if hovering {
            self.leave = None;
        } else {
            self.arm_leave(now);
        }
    }

    /// A direct close (a drawer opened over it — the drawers'
    /// `close_all` path): the box animates shut from its current depth,
    /// its height collapsing with it (the reference's `implicitHeight`
    /// Behavior).
    pub fn close(&mut self, now: Duration) {
        self.set_target(false, now);
        if self.height.is_some() {
            self.retarget_height(0.0, now);
        }
    }

    /// Drops the popout at once (a tray menu that turned out empty or
    /// vanished): no identity survives, so a later answer cannot reopen
    /// it and the next focus starts fresh.
    pub fn dismiss(&mut self) {
        self.current = None;
        self.progress = 0.0;
        self.leg = None;
        self.center_leg = None;
        self.height = None;
        self.height_leg = None;
        self.fade = 1.0;
        self.fade_leg = None;
        self.leave = None;
        self.ready = true;
        self.target_open = false;
        self.pinned = false;
    }

    /// Fires the grace deadline when it has come due. A not-yet-ready page
    /// (a tray menu still fetching) drops its identity instead of waiting
    /// forever: a late answer must never reopen a popout the pointer left.
    pub fn expire_due_leave(&mut self, now: Duration) {
        let due = matches!(self.leave, Some(at) if at <= now);
        if due {
            self.leave = None;
            if !self.ready {
                self.current = None;
            }
            self.set_target(false, now);
        }
    }

    /// Marks the current page renderable (a tray menu's layout arrived) or
    /// not (its fetch started). While not ready the box stays suppressed;
    /// the open restarts from zero when the content finally lands, so a
    /// late answer never paints one full-size frame.
    pub fn set_ready(&mut self, ready: bool, now: Duration) {
        if self.ready == ready {
            return;
        }
        self.ready = ready;
        crate::trace::hover_line(|| {
            format!("[hover] state ready={ready} current={:?}", self.current)
        });
        if ready {
            if self.current.is_some() {
                self.set_target(true, now);
                // No outgoing page survives the wait (the box was
                // suppressed), so the arriving page shows directly as the
                // box opens.
                self.fade = 1.0;
                self.fade_leg = None;
            }
        } else {
            // Hide until the content arrives: no empty paper box, and no
            // half-grown box snapped to full size on the late answer.
            self.progress = 0.0;
            self.leg = None;
            self.height = None;
            self.height_leg = None;
            // Keep the item the box was heading for (the morph is dropped,
            // its destination is not): the ready box opens on that item.
            if let Some(leg) = self.center_leg.take() {
                self.center = leg.to;
            }
            self.fade = 1.0;
            self.fade_leg = None;
        }
    }

    /// The current page's measured height (the wiring passes the render
    /// page's `page_size`): morphs between pages, snaps when nothing
    /// shows so an idle popout never wakes up.
    pub fn set_extent(&mut self, height: f32, now: Duration) {
        self.page_height = height.max(0.0);
        let target = if self.target_open { self.page_height } else { 0.0 };
        match self.height {
            // First measurement: no growth from zero on the first open
            // (the reference sets the item's height before its box has
            // any width).
            None => self.height = Some(target),
            Some(_) => self.retarget_height(target, now),
        }
    }

    /// Advances the in-flight animation to `now`.
    pub fn tick(&mut self, now: Duration) {
        if let Some(leg) = self.leg {
            let elapsed = now.saturating_sub(leg.start);
            if elapsed >= leg.duration {
                self.progress = leg.to;
                self.leg = None;
            } else {
                let fraction = elapsed.as_secs_f32() / leg.duration.as_secs_f32();
                self.progress = leg.from + (leg.to - leg.from) * fraction;
            }
        }
        advance_scalar(&mut self.center, &mut self.center_leg, now);
        advance_scalar(&mut self.fade, &mut self.fade_leg, now);
        if let Some(height) = &mut self.height {
            advance_scalar(height, &mut self.height_leg, now);
        }
    }

    /// Whether a box open/close, center, height or cross-fade leg is in
    /// flight (the pace timer's bounded-cadence signal; graces wait for
    /// their exact deadline).
    pub fn is_animating(&self) -> bool {
        self.leg.is_some()
            || self.center_leg.is_some()
            || self.height_leg.is_some()
            || self.fade_leg.is_some()
    }

    /// Adopts reloaded motion timings, preserving every bit of state.
    pub fn reload_motion(&mut self, motion: MotionConfig) {
        self.motion = motion;
    }

    // -- Internals ---------------------------------------------------------

    /// Arms the `leave_ms` grace — but only while something can close (or
    /// a not-yet-ready page is still waiting for its answer). A pinned
    /// box (the Wi-Fi password entry) never arms: the keyboard owns the
    /// panel until the entry ends.
    fn arm_leave(&mut self, now: Duration) {
        if self.pinned {
            return;
        }
        if self.active() || (!self.ready && self.current.is_some()) {
            self.leave = Some(now + Duration::from_millis(self.motion.leave_ms as u64));
        }
    }

    /// Retargets the box's depth. A flip mid-flight restarts from the
    /// CURRENT depth over the new target's duration; a retarget that
    /// would not cross the epsilon is a snap that arms no wakeup.
    fn set_target(&mut self, open: bool, now: Duration) {
        self.target_open = open;
        let to = if open { 1.0 } else { 0.0 };
        let from = self.progress;
        if (to - from).abs() <= Self::EPSILON {
            self.progress = to;
            self.leg = None;
            crate::trace::hover_line(|| {
                format!(
                    "[hover] state target={} snapped progress={to}",
                    if open { "open" } else { "close" }
                )
            });
            return;
        }
        let ms = if open { self.motion.open_ms } else { self.motion.close_ms } as u64;
        self.leg = Some(Leg { from, to, start: now, duration: Duration::from_millis(ms) });
        crate::trace::hover_line(|| {
            format!(
                "[hover] state target={} leg {from:.2}->{to:.2} over {ms}ms",
                if open { "open" } else { "close" }
            )
        });
    }

    /// Moves the box center: a snapped value while nothing showed (the
    /// first open), a morph from the current position on a switch.
    fn retarget_center(&mut self, center: f32, now: Duration, animate: bool) {
        if !animate {
            self.center = center;
            self.center_leg = None;
            return;
        }
        retarget_scalar(&mut self.center, &mut self.center_leg, center, now, self.motion.open_ms);
    }

    /// Morphs the height toward `target` (the open/close pace by
    /// direction), from the value currently displayed.
    fn retarget_height(&mut self, target: f32, now: Duration) {
        let Some(current) = &self.height else {
            return;
        };
        let ms = if target > eased_scalar(*current, self.height_leg) {
            self.motion.open_ms
        } else {
            self.motion.close_ms
        };
        let mut height = *current;
        retarget_scalar(&mut height, &mut self.height_leg, target, now, ms);
        self.height = Some(height);
    }
}

/// The displayed value of an animated scalar: the leg's timeline through
/// the pinned spatial curve, settled targets exact.
fn eased_scalar(value: f32, leg: Option<Leg>) -> f32 {
    match leg {
        Some(leg) if leg.to != leg.from => {
            let q = ((value - leg.from) / (leg.to - leg.from)).clamp(0.0, 1.0);
            // Grow on the open curve, collapse on the close one (the
            // drawers' own directional rule).
            leg.from + (leg.to - leg.from) * drawer::eased(q, leg.to > leg.from)
        }
        _ => value,
    }
}

/// Advances one linear scalar leg to `now`, retiring it at its deadline.
fn advance_scalar(value: &mut f32, leg: &mut Option<Leg>, now: Duration) {
    let Some(current) = *leg else {
        return;
    };
    let elapsed = now.saturating_sub(current.start);
    if elapsed >= current.duration {
        *value = current.to;
        *leg = None;
    } else {
        let fraction = elapsed.as_secs_f32() / current.duration.as_secs_f32();
        *value = current.from + (current.to - current.from) * fraction;
    }
}

/// Retargets one scalar from its displayed value (a mid-flight retarget
/// never jumps back to the linear base). A zero-duration move snaps.
fn retarget_scalar(value: &mut f32, leg: &mut Option<Leg>, target: f32, now: Duration, ms: u32) {
    // S27: the draw re-measures the page every sweep and re-asserts the
    // box height. A leg already flying at this exact target keeps its
    // start — a re-arm would reset `start` each tick and the leg would
    // never retire (measured: the popout height crawled 57→40 px over
    // 3 idle seconds). A genuinely NEW target retargets below.
    if leg.is_some_and(|current| current.to == target) {
        return;
    }
    let current = eased_scalar(*value, *leg);
    *value = current;
    if ms == 0 || (target - current).abs() <= PopoutState::EPSILON {
        *value = target;
        *leg = None;
        return;
    }
    *leg = Some(Leg {
        from: current,
        to: target,
        start: now,
        duration: Duration::from_millis(ms as u64),
    });
}

// ---------------------------------------------------------------------------
// Pointer routing (the Interactions.qml rules, pure)
// ---------------------------------------------------------------------------

/// What the pointer is over, in popout terms — the rail-hover half of the
/// routing decision, decided by the caller (which rail item, whether the
/// box contains the point).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PopoutPointerHit {
    /// A rail item whose popout is `Popout`.
    Rail(Popout),
    /// The rail under the pointer carries no popout (an item without
    /// one, or blank rail).
    RailBlank,
    /// The shown popout box.
    Box,
}

/// One decided popout pointer transition; the caller applies it onto
/// [`PopoutState`] at its own instant.
#[derive(Clone, Debug, PartialEq)]
pub enum PopoutPointerEvent {
    /// Open (or switch to) this popout.
    Open(Popout),
    /// Re-assert the current popout: an armed grace cancels, the center
    /// refreshes.
    Keep,
    /// The box hover entered or left.
    Hover(bool),
    /// Arm the leave grace (a rail without a popout, or off both rail
    /// and box).
    Blank,
}

/// The popout routing decision, mirroring `drawer_pointer_events`'s
/// rules: an identical re-hit decides nothing; entering the box sets the
/// hover (cancels the grace); moving onto a rail item opens or re-asserts
/// its popout; a rail without a popout — and leaving both rail and box —
/// arms the grace exactly once (a redundant leave never resets it; a
/// hover leave already armed it, so it carries alone).
pub fn popout_pointer_events(
    state: &PopoutState,
    prev: Option<PopoutPointerHit>,
    next: Option<PopoutPointerHit>,
) -> Vec<PopoutPointerEvent> {
    // An identical re-hit decides nothing — a resting pointer, a wiggle
    // or a repeated leave never re-fires, re-arms or resets a grace.
    if prev == next {
        return Vec::new();
    }
    let mut events = Vec::new();
    // The hover delta first: entering the box cancels the grace, leaving
    // it arms one (the drawer routing's conditional-leave rule).
    let next_hover = next.as_ref().is_some_and(|hit| matches!(hit, PopoutPointerHit::Box));
    if next_hover != state.hovered() {
        events.push(PopoutPointerEvent::Hover(next_hover));
    }
    // The focus delta: a rail item opens or re-asserts its popout. A
    // popout that still lives — open, opening, or waiting for its
    // content — re-asserts. S9: a popout the grace already closed
    // (identity kept for reopen) opens AGAIN: the box must come back,
    // and a tray menu's cleared tree must re-fetch — a `Keep` here is
    // exactly what made the updater's hover work once and never again.
    if let Some(PopoutPointerHit::Rail(popout)) = &next {
        let live = state.current() == Some(popout) && state.wants_content();
        if live {
            events.push(PopoutPointerEvent::Keep);
        } else {
            events.push(PopoutPointerEvent::Open(popout.clone()));
        }
    }
    // The blank arm: rail without a popout, or off both surfaces — but
    // only on fresh evidence (a leave that already armed, or a blank
    // that stayed blank across the strip boundary, never resets it).
    let blank = matches!(next, None | Some(PopoutPointerHit::RailBlank));
    let hover_armed = events.contains(&PopoutPointerEvent::Hover(false));
    // Only a blank hit that ALREADY routed resets nothing; a fresh None
    // (no memory — the first motion on the strip, or after a leave) is
    // new evidence and arms like any other blank.
    let already_blank = matches!(prev, Some(PopoutPointerHit::RailBlank));
    if blank && !hover_armed && !already_blank {
        events.push(PopoutPointerEvent::Blank);
    }
    events
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The Ink motion: open 420 ms, close 240 ms, leave 220 ms.
    fn motion() -> MotionConfig {
        MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 }
    }

    fn state() -> PopoutState {
        PopoutState::new(motion())
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn audio() -> Popout {
        Popout::Audio { device: Device::Output }
    }

    fn mic() -> Popout {
        Popout::Audio { device: Device::Mic }
    }

    fn close_to(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 1e-4, "progress {actual} != {expected}");
    }

    #[test]
    fn a_fresh_popout_is_idle_and_arms_nothing() {
        let s = state();
        assert_eq!(s.current(), None);
        assert!(!s.showing());
        assert!(!s.active());
        assert!(!s.hovered());
        assert_eq!(s.eased(), 0.0);
        assert_eq!(s.next_wakeup(), None, "idle state must not wake up");
        // A blank rail with nothing open arms nothing either.
        let mut s = state();
        s.blank_rail(ms(0));
        assert_eq!(s.next_wakeup(), None, "nothing open, no grace");
    }

    #[test]
    fn focusing_a_rail_item_opens_its_popout_at_the_configured_pace() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        assert_eq!(s.current(), Some(&audio()));
        assert_eq!(s.center(), 300.0);
        assert_eq!(s.next_wakeup(), Some(ms(420)), "the open leg's deadline");
        s.tick(ms(210));
        close_to(s.progress, 0.5);
        assert!(s.showing());
        s.tick(ms(420));
        close_to(s.eased(), 1.0);
        assert_eq!(s.next_wakeup(), None, "settled open arms nothing");
    }

    #[test]
    fn focusing_another_item_switches_the_box_without_resetting() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(105)); // a quarter open
        s.focus(Popout::ActiveWindow, 500.0, ms(105));
        assert_eq!(s.current(), Some(&Popout::ActiveWindow));
        // The center morphs from where it was, never jumping to the new item.
        assert_eq!(s.center(), 300.0);
        close_to(s.progress, 0.25);
        // The open leg continues and the cross-fade runs alongside it.
        assert_eq!(s.next_wakeup(), Some(ms(305)), "the cross-fade's earlier deadline");
        s.tick(ms(420));
        close_to(s.progress, 1.0);
        s.tick(ms(525));
        close_to(s.center(), 500.0);
    }

    #[test]
    fn speaker_and_mic_are_different_popouts_and_switch() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(420));
        s.focus(mic(), 340.0, ms(420));
        assert_eq!(s.current(), Some(&mic()));
        assert_eq!(s.center(), 300.0, "the switch slides from the old item");
        s.tick(ms(840));
        close_to(s.center(), 340.0);
    }

    #[test]
    fn switching_content_cross_fades_from_zero_and_settles() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(420));
        close_to(s.fade(), 1.0);
        s.focus(mic(), 300.0, ms(420));
        close_to(s.fade(), 0.0);
        s.tick(ms(520));
        let mid = s.fade();
        assert!(mid > 0.0 && mid < 1.0, "mid cross-fade, got {mid}");
        s.tick(ms(620));
        close_to(s.fade(), 1.0);
    }

    #[test]
    fn the_page_height_snaps_first_and_morphs_between_pages() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(1));
        s.set_extent(100.0, ms(1));
        close_to(s.height_or(0.0), 100.0);
        // A taller page morphs from the current height.
        s.set_extent(260.0, ms(500));
        close_to(s.height_or(0.0), 100.0);
        s.tick(ms(710));
        let mid = s.height_or(0.0);
        assert!(mid > 100.0 && mid < 260.0, "mid morph, got {mid}");
        s.tick(ms(920));
        close_to(s.height_or(0.0), 260.0);
        // A close collapses it, and nothing wakes once settled.
        s.close(ms(920));
        s.tick(ms(1_160));
        close_to(s.height_or(0.0), 0.0);
        assert_eq!(s.next_wakeup(), None);
    }

    /// The F18 laptop report, rehearsed at the state level with the
    /// production drive's exact shape: the extent is only ever set by a
    /// DRAW (the frame's sweep re-measures the live page), and the pace
    /// loop ticks while the state owes wakeups. A settled-open Wi-Fi
    /// panel (a real network list, tall) switches to the audio page
    /// (short): the box must morph DOWN to the audio page's height and
    /// settle there — and the reverse switch must morph UP. Regression
    /// guard for «paso de la lista de wifi y paso al de audio, aun se
    /// mantiene el tamaño del hover».
    #[test]
    fn a_switch_between_open_panels_settles_the_box_at_the_new_page_s_height() {
        const WIFI_PAGE: f32 = 620.0;
        const AUDIO_PAGE: f32 = 296.0;
        // The production drive: one draw = re-measure the CURRENT page's
        // height; one pace step = tick to the earliest owed instant.
        fn drive(s: &mut PopoutState, page_height: f32, mut now: Duration) -> Duration {
            let mut guard = 0;
            while let Some(at) = s.next_wakeup() {
                now = now.max(at);
                s.tick(now);
                s.expire_due_leave(now);
                s.set_extent(page_height, now); // the draw's re-measure
                guard += 1;
                assert!(guard < 200, "the drive never settled");
            }
            now
        }
        let ms = |value: u64| Duration::from_millis(value);

        // The Wi-Fi panel settled open (the pointer rested on it; the
        // draws re-measured the tall page until the box settled).
        let mut s = state();
        s.focus(Popout::Wifi, 300.0, ms(0));
        s.set_extent(WIFI_PAGE, ms(0));
        let now = drive(&mut s, WIFI_PAGE, ms(0));
        close_to(s.height_or(0.0), WIFI_PAGE);
        assert_eq!(s.next_wakeup(), None, "settled open arms nothing");

        // The pointer rests on the box (the user reads the list), then
        // leaves it and lands on the speaker item: the router sends the
        // hover enter, the hover leave and the switch, applied in order.
        let now_ms = now.as_millis() as u64;
        let events = popout_pointer_events(&s, Some(PopoutPointerHit::Rail(Popout::Wifi)), Some(PopoutPointerHit::Box));
        assert_eq!(events, vec![PopoutPointerEvent::Hover(true)]);
        s.set_hover(true, ms(now_ms));
        let events = popout_pointer_events(&s, Some(PopoutPointerHit::Box), Some(PopoutPointerHit::Rail(audio())));
        assert_eq!(events, vec![PopoutPointerEvent::Hover(false), PopoutPointerEvent::Open(audio())]);
        for event in events {
            match event {
                PopoutPointerEvent::Hover(hovering) => s.set_hover(hovering, ms(now_ms)),
                PopoutPointerEvent::Open(popout) => s.focus(popout, 340.0, ms(now_ms)),
                _ => unreachable!(),
            }
        }
        // The next draw re-measures the AUDIO page and the box morphs
        // down to it, settling exactly there.
        let now = ms(now_ms);
        s.set_extent(AUDIO_PAGE, now);
        let now = drive(&mut s, AUDIO_PAGE, now);
        close_to(s.height_or(0.0), AUDIO_PAGE);
        assert_eq!(s.next_wakeup(), None, "the switch must settle, not hover tall forever");

        // The reverse switch (audio → wifi) morphs UP to the tall page.
        s.focus(Popout::Wifi, 300.0, now);
        s.set_extent(WIFI_PAGE, now);
        drive(&mut s, WIFI_PAGE, now);
        close_to(s.height_or(0.0), WIFI_PAGE);
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn a_not_ready_page_is_suppressed_and_reopens_from_zero() {
        let mut s = state();
        s.focus(Popout::TrayMenu { key: "updater".into() }, 600.0, ms(0));
        s.set_ready(false, ms(0));
        s.tick(ms(420));
        assert!(!s.ready());
        assert!(!s.showing(), "no empty box while the menu loads");
        assert_eq!(s.center(), 600.0, "the ready box opens on its item");
        s.set_ready(true, ms(420));
        assert!(s.ready());
        s.tick(ms(630));
        let mid = s.progress;
        assert!(mid > 0.0 && mid < 1.0, "the box opens from zero, got {mid}");
        s.tick(ms(840));
        close_to(s.progress, 1.0);
    }

    #[test]
    fn switching_away_from_a_loading_tray_menu_shows_the_new_page() {
        let mut s = state();
        s.focus(Popout::TrayMenu { key: "updater".into() }, 600.0, ms(0));
        s.set_ready(false, ms(0));
        // The pointer moves to the speaker while the menu still loads: the
        // audio page is renderable and opens normally.
        s.focus(audio(), 300.0, ms(10));
        assert!(s.ready(), "a non-tray page needs no tray layout");
        s.tick(ms(430));
        close_to(s.progress, 1.0);
        assert!(s.showing());
    }

    #[test]
    fn re_focusing_the_same_popout_cancels_an_armed_grace() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(420));
        s.blank_rail(ms(420));
        assert_eq!(s.next_wakeup(), Some(ms(640)), "the grace armed");
        s.focus(audio(), 300.0, ms(500));
        assert_eq!(s.next_wakeup(), None, "back on the item: grace cancelled");
        // And keep() does the same for the crossing-back case.
        s.blank_rail(ms(500));
        s.keep(300.0, ms(510));
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn a_rail_item_without_a_popout_arms_the_grace_which_closes() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(420));
        s.blank_rail(ms(420));
        assert_eq!(s.next_wakeup(), Some(ms(640)));
        s.tick(ms(639));
        s.expire_due_leave(ms(639));
        assert!(s.showing(), "one millisecond early");
        s.expire_due_leave(ms(640));
        assert_eq!(
            s.next_wakeup(),
            Some(ms(640 + 240)),
            "the popout closes through its close leg"
        );
        s.tick(ms(640 + 240));
        close_to(s.progress, 0.0);
        assert!(!s.showing());
        assert_eq!(s.next_wakeup(), None);
    }

    #[test]
    fn crossing_into_the_box_cancels_the_grace_and_leaving_rearms_it() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(420));
        s.blank_rail(ms(420));
        s.set_hover(true, ms(430));
        assert_eq!(s.next_wakeup(), None, "hover cancelled the grace");
        s.tick(ms(5_000));
        s.expire_due_leave(ms(5_000));
        assert!(s.showing(), "a hovered box never self-closes");
        s.set_hover(false, ms(5_000));
        assert_eq!(s.next_wakeup(), Some(ms(5_220)), "leaving re-arms");
    }

    #[test]
    fn hover_leaving_a_closed_popout_arms_nothing() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(420));
        s.close(ms(420));
        s.tick(ms(660));
        assert!(!s.active());
        s.set_hover(false, ms(700));
        assert_eq!(s.next_wakeup(), None, "nothing showing, no grace");
    }

    #[test]
    fn a_direct_close_animates_shut_from_the_current_depth() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(210)); // half open
        s.close(ms(210));
        assert_eq!(s.next_wakeup(), Some(ms(210 + 240)), "the close leg's deadline");
        s.tick(ms(210 + 240));
        close_to(s.progress, 0.0);
        // The box still names its popout while closed: the next focus
        // re-opens it without a switch.
        assert_eq!(s.current(), Some(&audio()));
    }

    #[test]
    fn a_motion_reload_adopts_new_timings_and_preserves_state() {
        let mut s = PopoutState::new(MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 });
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(100));
        s.reload_motion(MotionConfig { open_ms: 100, close_ms: 50, leave_ms: 30 });
        close_to(s.progress, 100.0 / 420.0);
        s.tick(ms(420)); // the recorded leg completes
        close_to(s.progress, 1.0);
        s.set_hover(false, ms(420));
        assert_eq!(s.next_wakeup(), Some(ms(450)), "the new leave_ms");
    }

    // -- Router -----------------------------------------------------------

    use PopoutPointerHit::{Box, Rail, RailBlank};

    #[test]
    fn the_pin_keeps_the_panel_open_while_the_keyboard_owns_it() {
        // F18 T2 (S4): the Wi-Fi password entry pins the box — the
        // user is typing; the pointer may leave and the panel stays.
        let mut s = state();
        s.focus(Popout::Wifi, 300.0, ms(0));
        s.tick(ms(420));
        s.set_pinned(true);
        // Leaving the box (hover off, blank rail) arms nothing.
        s.set_hover(false, ms(500));
        s.blank_rail(ms(500));
        assert_eq!(s.next_wakeup(), None, "a pinned box never arms the leave grace");
        s.expire_due_leave(ms(2_000));
        assert!(s.showing(), "the panel stays while the user types");
        // Releasing the pin restores the ordinary leave behavior.
        s.set_pinned(false);
        s.set_hover(false, ms(2_100));
        assert_eq!(s.next_wakeup(), Some(ms(2_320)), "released, the grace arms again");
        // Pinning cancels an already-armed grace (typing began mid-grace).
        let mut s = state();
        s.focus(Popout::Wifi, 300.0, ms(0));
        s.tick(ms(420));
        s.blank_rail(ms(420));
        assert!(s.next_wakeup().is_some(), "the grace armed");
        s.set_pinned(true);
        assert_eq!(s.next_wakeup(), None, "pinning cancels the armed grace");
        // A dismiss (a drawer opened over it) drops the pin with the rest.
        s.dismiss();
        assert!(!s.pinned());
    }

    #[test]
    fn repeated_hits_decide_nothing() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        let events = popout_pointer_events(&s, Some(Rail(audio())), Some(Rail(audio())));
        assert!(events.is_empty(), "a resting pointer re-fires nothing");
    }

    #[test]
    fn moving_between_items_opens_then_switches() {
        let mut s = state();
        let open = popout_pointer_events(&s, None, Some(Rail(audio())));
        assert_eq!(open, vec![PopoutPointerEvent::Open(audio())]);
        s.focus(audio(), 300.0, ms(0));
        let switch = popout_pointer_events(&s, Some(Rail(audio())), Some(Rail(mic())));
        assert_eq!(switch, vec![PopoutPointerEvent::Open(mic())]);
    }

    #[test]
    fn a_rail_without_a_popout_arms_exactly_once_and_off_strip_never_resets() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        let armed = popout_pointer_events(&s, Some(Rail(audio())), Some(RailBlank));
        assert_eq!(armed, vec![PopoutPointerEvent::Blank]);
        // A rail blank that stays blank across the strip boundary decides
        // nothing more: the armed grace is never reset.
        let again = popout_pointer_events(&s, Some(RailBlank), None);
        assert!(again.is_empty(), "off both rail and box: already armed");
        let same = popout_pointer_events(&s, Some(RailBlank), Some(RailBlank));
        assert!(same.is_empty());
    }

    #[test]
    fn a_fresh_rail_blank_still_reports_blank() {
        let mut s = state();
        let events = popout_pointer_events(&s, None, Some(RailBlank));
        assert_eq!(events, vec![PopoutPointerEvent::Blank]);
    }

    #[test]
    fn a_known_empty_menu_identity_is_remembered_per_item() {
        // F17 T11 S14: the live Cachy-Update applet's Menu=/MenuBar answered
        // EMPTY. The identity is remembered so the rail decision routes the
        // title tip from then on; a different service or path is a different
        // menu and never matches.
        let mut s = state();
        assert!(!s.tray_menu_known_empty_state().is_some(), "nothing recorded yet");
        s.note_tray_menu_empty(":1.35", "/MenuBar");
        assert_eq!(s.tray_menu_known_empty_state(), Some((":1.35", "/MenuBar")));
        assert_ne!(s.tray_menu_known_empty_state(), Some((":1.35", "/Other")), "another path is another menu");
        assert_ne!(s.tray_menu_known_empty_state(), Some((":1.99", "/MenuBar")), "another service is another menu");
    }

    #[test]
    fn the_known_empty_memory_survives_a_dropped_popout() {
        // The empty answer is a fact about the ITEM's menu, not about the
        // box: dropping the popout (leave-expiry, dismiss) never unlearns it,
        // so a reopen routes the tip instead of a fetch that stays empty.
        let mut s = state();
        s.focus(Popout::TrayMenu { key: "u".into() }, 100.0, ms(0));
        s.note_tray_menu_empty(":1.35", "/MenuBar");
        s.dismiss();
        assert_eq!(s.tray_menu_known_empty_state(), Some((":1.35", "/MenuBar")));
    }

    #[test]
    fn an_empty_menu_answer_converts_the_open_popout_to_the_tip() {
        // The real chain, state level: hover #1 routes the menu, the box is
        // suppressed while the fetch runs, the answer is EMPTY — and the tip
        // must take over at once so the hover still answers (S14).
        let mut s = state();
        s.focus(Popout::TrayMenu { key: "u".into() }, 540.0, ms(0));
        s.set_ready(false, ms(0));
        assert!(!s.ready() && s.wants_content(), "suppressed while fetching");
        s.note_tray_menu_empty(":1.35", "/MenuBar");
        // The wiring refocuses the tip (ready by default) and re-arms ready.
        s.focus(Popout::TrayTip { key: "u".into() }, 540.0, ms(2));
        s.set_ready(true, ms(2));
        assert!(s.ready(), "hover #1 answers with the tip");
        // Hover #2 re-asserts the living tip: one Keep, no re-fetch, and
        // the box is never suppressed again.
        let events = popout_pointer_events(&s, None, Some(Rail(Popout::TrayTip { key: "u".into() })));
        assert_eq!(events, vec![PopoutPointerEvent::Keep], "the second hover keeps a living tip");
        assert!(s.ready());
    }

    #[test]
    fn box_hover_hands_off_and_returning_to_the_item_reasserts() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        let enter = popout_pointer_events(&s, Some(Rail(audio())), Some(Box));
        assert_eq!(enter, vec![PopoutPointerEvent::Hover(true)]);
        s.set_hover(true, ms(0));
        // Cross back to the same item: hover clears and the popout
        // re-asserts (the grace the hover-leave armed cancels again).
        let back = popout_pointer_events(&s, Some(Box), Some(Rail(audio())));
        assert_eq!(
            back,
            vec![PopoutPointerEvent::Hover(false), PopoutPointerEvent::Keep]
        );
    }

    #[test]
    fn leaving_the_box_off_both_surfaces_arms_through_the_hover_delta() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.set_hover(true, ms(0));
        let events = popout_pointer_events(&s, Some(Box), None);
        assert_eq!(events, vec![PopoutPointerEvent::Hover(false)]);
        // The hover-leave arms; a second leave decides nothing more.
        s.set_hover(false, ms(0));
        let again = popout_pointer_events(&s, None, None);
        assert!(again.is_empty());
    }

    #[test]
    fn moving_between_two_popout_items_never_flaps_through_blank() {
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        let events =
            popout_pointer_events(&s, Some(Rail(audio())), Some(Rail(Popout::ActiveWindow)));
        assert_eq!(events, vec![PopoutPointerEvent::Open(Popout::ActiveWindow)]);
    }

    /// The wiring's own event mapping (main.rs `apply_popout_events`):
    /// the same decisions onto the same state, so the tests below run
    /// the real hover → popout lifecycle instead of guessing at it.
    fn apply(s: &mut PopoutState, event: PopoutPointerEvent, center: f32, now: Duration) {
        match event {
            PopoutPointerEvent::Open(popout) => s.focus(popout, center, now),
            PopoutPointerEvent::Keep => s.keep(center, now),
            PopoutPointerEvent::Hover(hovering) => s.set_hover(hovering, now),
            PopoutPointerEvent::Blank => s.blank_rail(now),
        }
    }

    #[test]
    fn re_hovering_the_same_item_after_the_grace_closed_opens_again() {
        // S9: the updater's tray hover showed once and then never again.
        // The close keeps the popout's identity ("for reopen"), and
        // every later hover of the SAME item decided `Keep`, which only
        // cancels a grace — so the box stayed shut forever. The full
        // event sequence decides it, not a guess:
        let tip = Popout::TrayTip { key: "updater".into() };
        let mut s = state();
        // Hover 1: the fresh identity opens from zero.
        for event in popout_pointer_events(&s, None, Some(Rail(tip.clone()))) {
            apply(&mut s, event, 600.0, ms(0));
        }
        s.tick(ms(420));
        assert!(s.showing(), "the first hover shows the box");
        // The pointer sweeps off the rail: a fresh leave arms the grace.
        let events = popout_pointer_events(&s, Some(Rail(tip.clone())), None);
        assert_eq!(events, vec![PopoutPointerEvent::Blank]);
        apply(&mut s, events[0].clone(), 600.0, ms(500));
        // The grace expires and the box closes; the identity stays for
        // reopen (a not-ready page would drop it instead).
        s.tick(ms(720));
        s.expire_due_leave(ms(720));
        s.tick(ms(960));
        assert!(!s.showing());
        assert_eq!(s.current(), Some(&tip), "the closed popout keeps its identity");
        // Hover 2 — the SAME item. The popout must open again.
        let events = popout_pointer_events(&s, None, Some(Rail(tip.clone())));
        assert_eq!(
            events,
            vec![PopoutPointerEvent::Open(tip.clone())],
            "a shut box re-decides Open, never Keep"
        );
        for event in events {
            apply(&mut s, event, 600.0, ms(1_000));
        }
        s.tick(ms(1_420));
        assert!(s.showing(), "the same item's popout comes back");
    }

    #[test]
    fn re_hovering_during_the_close_reverses_from_the_live_depth() {
        // The pointer returns while the grace already started the close
        // leg: the re-assert reverses the close from its live depth
        // instead of finishing it under a resting hover.
        let mut s = state();
        s.focus(audio(), 300.0, ms(0));
        s.tick(ms(420));
        s.blank_rail(ms(420));
        s.tick(ms(640));
        s.expire_due_leave(ms(640));
        s.tick(ms(760)); // halfway down the close leg
        let mid = s.progress;
        assert!(mid > 0.0 && mid < 1.0, "mid close, got {mid}");
        s.keep(300.0, ms(760));
        s.tick(ms(760 + 420));
        assert!(s.showing(), "the returning pointer re-opens the box");
        close_to(s.progress, 1.0);
    }
}
