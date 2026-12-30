//! F17 T14 (S19): the framed desktop's toast stack — the pure presence
//! model behind the corner's popup toasts.
//!
//! The notification daemon owns the truth: which notifications are
//! visible and when each expires. This module owns only the corner's
//! presence — how far the toast box has animated out of the frame band
//! and the morphing stack depth it currently renders at — exactly the
//! rail popouts' pattern ([`crate::desktop::popout::PopoutState`]), so
//! the geometry and the pixels can never disagree about the box.
//!
//! Like every model here it owns no timers: it reports the single next
//! instant it must be driven ([`ToastState::next_wakeup`]), and a
//! settled stack costs zero wakeups. Presence follows the model rows
//! the draw already sees: rows present → shown, rows gone → closed,
//! so no event path can strand a box (the wiring never calls [`show`]
//! or [`hide`] directly).

use std::time::Duration;

use crate::desktop::{drawer, MotionConfig};

/// One in-flight animation (drawer.rs `Leg`, mirrored: the box grows out
/// of the frame band at the configured open/close pace).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leg {
    from: f32,
    to: f32,
    start: Duration,
    duration: Duration,
}

/// The corner's toast presence: an eased `0.0..=1.0` depth fraction and
/// the morphing stack depth the frame renders at.
#[derive(Clone, Debug, PartialEq)]
pub struct ToastState {
    motion: MotionConfig,
    /// The presence target (the model rows decide it at the draw).
    target_open: bool,
    progress: f32,
    leg: Option<Leg>,
    /// The measured stack depth (logical px), morphed between draws.
    extent: Option<f32>,
    extent_leg: Option<Leg>,
}

impl ToastState {
    /// Smallest depth the frame treats as showing — the drawers' own
    /// threshold, so the corner's half-pixel rules hold for toasts too.
    const EPSILON: f32 = 1e-3;

    /// The close leg's pace in ms (S19 follow-up, «que la animacion de
    /// cerrar sea mas rapida»): toasts collapse at a pinned fast pace,
    /// faster than the configured close curve the panels keep, whatever
    /// the config says. The open leg stays at the configured pace.
    const CLOSE_MS: u32 = 120;

    /// A fresh, idle, closed state for one output.
    pub fn new(motion: MotionConfig) -> Self {
        Self {
            motion,
            target_open: false,
            progress: 0.0,
            leg: None,
            extent: None,
            extent_leg: None,
        }
    }

    /// S27 diagnosis: the raw presence leg and progress for the perf log.
    pub(crate) fn leg_debug(&self) -> Option<(f32, f32, u64, u64)> {
        self.leg.map(|leg| {
            (
                leg.from,
                leg.to,
                leg.start.as_millis() as u64,
                leg.duration.as_millis() as u64,
            )
        })
    }

    /// The eased presence fraction in `0.0..=1.0` — the drawers' own
    /// rule: the active leg's timeline through the pinned OPEN/CLOSE
    /// curve, settled targets exact.
    pub fn eased(&self) -> f32 {
        match self.leg {
            Some(leg) if leg.to != leg.from => {
                let q = ((self.progress - leg.from) / (leg.to - leg.from)).clamp(0.0, 1.0);
                leg.from + (leg.to - leg.from) * drawer::eased(q, leg.to > leg.from)
            }
            _ => self.progress,
        }
    }

    /// Whether the toast box occupies pixels (progress past epsilon —
    /// the corner's half-pixel rules make anything below invisible).
    pub fn showing(&self) -> bool {
        self.progress > Self::EPSILON
    }

    /// Whether an open/close or extent morph is in flight (the pace
    /// timer renders at its bounded cadence only while this holds).
    pub fn is_animating(&self) -> bool {
        self.leg.is_some() || self.extent_leg.is_some()
    }

    /// Jumps the presence and the measured depth to their legs' targets
    /// and retires the legs (S27): the frame's geometry union needs the
    /// settled extents at arm time; runs on a clone, never on live state.
    pub(crate) fn snap_to_target(&mut self) {
        if let Some(leg) = self.leg.take() {
            self.progress = leg.to;
        }
        if let Some(leg) = self.extent_leg.take() {
            self.extent = Some(leg.to);
        }
    }

    /// The animated stack depth, or `fallback` before the first draw
    /// measured the rows.
    pub fn extent_or(&self, fallback: f32) -> f32 {
        self.extent.map_or(fallback, |extent| eased_scalar(extent, self.extent_leg))
    }

    /// The next instant this state must be driven: the earliest
    /// animation-frame deadline. `None` means settled — driving this
    /// state would be a wasted wakeup.
    pub fn next_wakeup(&self) -> Option<Duration> {
        let mut earliest: Option<Duration> = None;
        for leg in [self.leg, self.extent_leg].into_iter().flatten() {
            let at = leg.start + leg.duration;
            if earliest.is_none_or(|current| at < current) {
                earliest = Some(at);
            }
        }
        earliest
    }

    /// Adopts a live reload's motion timings; the presence itself (open
    /// targets, legs) is preserved, like the drawers' own reload.
    pub fn reload_motion(&mut self, motion: MotionConfig) {
        self.motion = motion;
    }

    /// Marks the presence target open. Idempotent: an already opening
    /// (or open) box keeps its leg — a second notification grows the
    /// stack through the extent morph, never restarts the growth.
    pub fn show(&mut self, now: Duration) {
        self.set_target(true, now);
    }

    /// Marks the presence target closed. A closing box reverses from
    /// its live depth (the drawers' own reversibility rule).
    pub fn hide(&mut self, now: Duration) {
        self.set_target(false, now);
    }

    /// Morphs the stack depth toward `target` — the open pace growing,
    /// the pinned fast close pace shrinking — from the value currently
    /// displayed (a second toast never jumps the corner's height).
    pub fn set_extent(&mut self, target: f32, now: Duration) {
        let current = self.extent_or(target);
        let ms = if target > current { self.motion.open_ms } else { Self::CLOSE_MS };
        self.extent = Some(current);
        retarget_scalar(&mut self.extent, &mut self.extent_leg, target, now, ms);
    }

    /// Advances every in-flight animation to `now`; progress clamps at
    /// its target and the leg retires.
    pub fn drive(&mut self, now: Duration) {
        if let Some(current) = self.leg {
            let elapsed = now.saturating_sub(current.start);
            if elapsed >= current.duration {
                self.progress = current.to;
                self.leg = None;
            } else {
                let fraction = elapsed.as_secs_f32() / current.duration.as_secs_f32();
                self.progress = current.from + (current.to - current.from) * fraction;
            }
        }
        advance_scalar(&mut self.extent, &mut self.extent_leg, now);
    }

    /// Retargets the presence from the displayed depth (a mid-flight
    /// retarget never jumps back to the linear base). A zero-duration
    /// move snaps. Opening rides the configured pace; closing rides the
    /// pinned fast toast pace (`Self::CLOSE_MS`, toasts only — the
    /// panels keep the configured close curve).
    fn set_target(&mut self, open: bool, now: Duration) {
        // S27: the wiring calls show/hide on EVERY draw from the model
        // rows. A leg already flying at this target keeps its start — a
        // re-arm would reset `start` per tick, `elapsed` would never
        // reach the duration, and the corner would crawl closed at the
        // bezier-drift rate for seconds (measured: x fell 0.99→0.23
        // over 3 idle seconds, replanning + resizing + pool-swapping
        // every tick). Only a TARGET FLIP retargets from the displayed
        // value; a settled re-assert snaps below.
        if self.target_open == open && self.leg.is_some() {
            return;
        }
        self.target_open = open;
        let current = self.eased();
        self.progress = current;
        let target = if open { 1.0 } else { 0.0 };
        let ms = if open { self.motion.open_ms } else { Self::CLOSE_MS };
        if ms == 0 || (target - current).abs() <= Self::EPSILON {
            self.progress = target;
            self.leg = None;
            return;
        }
        self.leg = Some(Leg {
            from: current,
            to: target,
            start: now,
            duration: Duration::from_millis(u64::from(ms)),
        });
    }
}

/// The displayed value of an animated scalar: the leg's timeline through
/// the pinned spatial curve, settled targets exact (popout.rs's rule).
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
fn advance_scalar(value: &mut Option<f32>, leg: &mut Option<Leg>, now: Duration) {
    let Some(current) = *leg else {
        return;
    };
    let elapsed = now.saturating_sub(current.start);
    if elapsed >= current.duration {
        if let Some(value) = value.as_mut() {
            *value = current.to;
        }
        *leg = None;
    } else {
        let fraction = elapsed.as_secs_f32() / current.duration.as_secs_f32();
        if let Some(value) = value.as_mut() {
            *value = current.from + (current.to - current.from) * fraction;
        }
    }
}

/// Retargets one scalar from its displayed value (a mid-flight retarget
/// never jumps back to the linear base). A zero-duration move snaps.
fn retarget_scalar(value: &mut Option<f32>, leg: &mut Option<Leg>, target: f32, now: Duration, ms: u32) {
    // S27: the wiring re-asserts the measured depth on EVERY draw. A leg
    // already flying at this exact target keeps its start — a re-arm
    // would reset `start` each tick, `elapsed` would never reach the
    // duration, and the morph would crawl at the bezier-drift rate for
    // seconds (measured: the corner extent crawled 3 s per expiry). A
    // CHANGED target (the next toast row expiring) still retargets from
    // the displayed value below.
    if leg.is_some_and(|current| current.to == target) {
        return;
    }
    let current = value.map_or(target, |value| eased_scalar(value, *leg));
    *value = Some(current);
    if ms == 0 || (target - current).abs() <= ToastState::EPSILON {
        *value = Some(target);
        *leg = None;
        return;
    }
    *leg = Some(Leg {
        from: current,
        to: target,
        start: now,
        duration: Duration::from_millis(u64::from(ms)),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion() -> MotionConfig {
        MotionConfig { open_ms: 300, close_ms: 180, leave_ms: 150 }
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// S14 follow-up («que la animacion de cerrar sea mas rapida»): the
    /// toast stack's close leg runs at the pinned fast pace — 120 ms —
    /// NOT the configured close pace the panels keep, whatever the
    /// config says.
    #[test]
    fn the_toast_close_leg_runs_at_the_fast_pace() {
        let mut toasts = ToastState::new(MotionConfig { open_ms: 300, close_ms: 240, leave_ms: 150 });
        toasts.show(ms(0));
        toasts.drive(ms(300));
        assert_eq!(toasts.eased(), 1.0);

        toasts.hide(ms(1000));
        assert_eq!(
            toasts.next_wakeup(),
            Some(ms(1120)),
            "the presence close leg is 120 ms, not the configured close_ms"
        );
        toasts.drive(ms(1120));
        assert_eq!(toasts.eased(), 0.0, "closed exactly");

        // The stack depth shrinks at the same fast close leg.
        toasts.set_extent(220.0, ms(2000));
        toasts.drive(ms(2300));
        toasts.set_extent(150.0, ms(2500));
        assert_eq!(
            toasts.next_wakeup(),
            Some(ms(2620)),
            "the extent shrink leg is 120 ms too"
        );
    }

    #[test]
    fn presence_opens_at_the_configured_pace_and_closes_fast() {
        let mut toasts = ToastState::new(motion());
        assert!(!toasts.showing());
        assert_eq!(toasts.next_wakeup(), None, "idle: no wakeups");

        toasts.show(ms(100));
        assert!(toasts.showing() == false, "the leg has not advanced yet");
        assert!(toasts.is_animating());
        assert_eq!(toasts.next_wakeup(), Some(ms(400)), "open_ms arms the wakeup");

        toasts.drive(ms(400));
        assert_eq!(toasts.eased(), 1.0, "settled exactly");
        assert!(!toasts.is_animating());
        assert_eq!(toasts.next_wakeup(), None, "settled: no wakeups");

        toasts.hide(ms(1000));
        assert_eq!(
            toasts.next_wakeup(),
            Some(ms(1120)),
            "the close leg is the pinned fast 120 ms, not close_ms"
        );
        toasts.drive(ms(1120));
        assert_eq!(toasts.eased(), 0.0, "closed exactly");
        assert!(!toasts.showing());
        assert_eq!(toasts.next_wakeup(), None);
    }

    #[test]
    fn a_mid_flight_flip_reverses_from_the_displayed_depth() {
        let mut toasts = ToastState::new(motion());
        toasts.show(ms(0));
        toasts.drive(ms(150)); // halfway through the 300ms open
        let shown = toasts.eased();
        assert!(shown > 0.05 && shown < 0.999, "mid-flight: {shown}");

        toasts.hide(ms(150));
        let reversed = toasts.eased();
        assert!(
            (reversed - shown).abs() < 0.05,
            "the close starts from the displayed depth, never the base: {reversed} vs {shown}"
        );
    }

    #[test]
    fn the_extent_morphs_between_draws_and_an_empty_stack_snaps_shut() {
        let mut toasts = ToastState::new(motion());
        assert_eq!(toasts.extent_or(92.0), 92.0, "never measured: the fallback");

        toasts.set_extent(150.0, ms(0));
        toasts.drive(ms(300));
        assert_eq!(toasts.extent_or(0.0), 150.0);

        // A second toast deepens the stack at the open pace.
        toasts.set_extent(220.0, ms(1000));
        assert_eq!(toasts.next_wakeup(), Some(ms(1300)));
        toasts.drive(ms(1300));
        assert_eq!(toasts.extent_or(0.0), 220.0);

        // Shrinking runs at the pinned fast close leg.
        toasts.set_extent(150.0, ms(2000));
        assert_eq!(toasts.next_wakeup(), Some(ms(2120)));
    }

    #[test]
    fn reload_keeps_the_presence_and_adopts_the_open_pace() {
        let mut toasts = ToastState::new(motion());
        toasts.show(ms(0));
        toasts.drive(ms(300));
        let mut fresh = MotionConfig { open_ms: 200, close_ms: 100, leave_ms: 150 };
        toasts.reload_motion(fresh.clone());
        // The reload retunes the OPEN leg; the close leg stays the
        // pinned fast 120 ms whatever the config says.
        toasts.hide(ms(10));
        assert_eq!(
            toasts.next_wakeup(),
            Some(ms(130)),
            "the close stays at the fast 120 ms after a reload"
        );
        toasts.drive(ms(130));
        assert!(!toasts.showing());
        toasts.show(ms(200));
        assert_eq!(toasts.next_wakeup(), Some(ms(400)), "the new open_ms drives");
        assert!(toasts.is_animating(), "the presence itself survived the reload");
        let _ = &mut fresh;
    }
}
