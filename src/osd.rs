//! F13 T1 — OSD state machine: what to show, when, for how long. Pure state;
//! no I/O, no rendering, no Wayland (T2 renders, T3 wires).
//!
//! The shell shows one floating indicator at a time for volume, mic and
//! software brightness (S1). It must react to state changes from any source
//! — media keys, external apps, its own sliders — without changing shortcuts
//! (S2), and surface the gammastep brightness the shell already manages (S3).
//!
//! Rules, driven by the real semantics of `audio.rs` and `main.rs`:
//! - Snapshots are compared normalized; an unchanged device never retriggers.
//!   Audio pushes only-on-change events plus *forced* refreshes (panel open,
//!   write resync), and forced does not mean changed.
//! - The first snapshot ever seen per device is a silent baseline: shell
//!   startup must not pop the OSD.
//! - Availability transitions are never level/mute changes and never
//!   trigger: a device going away must not surface the zeroed/bogus-unmuted
//!   fields `DeviceState::unavailable` leaves behind, and its return must
//!   not pop the OSD. Both directions re-baseline silently.
//! - Every accepted change (audio or brightness) switches the shown
//!   indicator and restarts exactly one expiry window on monotonic time;
//!   duplicates neither retrigger nor refresh it.

/// T2: themed indicator pixels for [`Osd::active`] snapshots. T3 hands the
/// frames to a Wayland layer surface; the state machine stays pixel-free.
#[path = "osd/view.rs"]
pub mod view;

/// T3: the passive Wayland overlay (layer surface, configure lifecycle,
/// pooled painting). Declared through `#[path]` so the `osd_view`
/// integration harness compiles the same module tree as the binary.
#[path = "osd/window.rs"]
pub mod window;

use std::time::{Duration, Instant};

/// How long the indicator stays up after the last accepted change. Every
/// change restarts the single window; the OSD hides once, at its deadline.
pub const OSD_VISIBLE: Duration = Duration::from_millis(1500);

/// Which device an audio snapshot describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsdDevice {
    /// Default sink.
    Output,
    /// Default source (microphone).
    Mic,
}

/// The indicator currently on screen. Mirrors the real scales: volume is
/// linear (`1.0` == 100%, `> 1.0` is wpctl boost, capped at 1.5), mic keeps
/// its level optional (`DeviceState::volume` may be unknown while
/// available), brightness is the shell's software percent, `0.0..=100.0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OsdKind {
    /// Output volume/mute.
    Output { volume: Option<f64>, muted: bool },
    /// Microphone level and mute.
    Mic { volume: Option<f64>, muted: bool },
    /// Software brightness percent (gammastep `-b`).
    Brightness { value: f32 },
}

/// Normalized per-device snapshot; exactly the fields the OSD cares about,
/// with `available` as the source of truth for the rest, like
/// `audio::DeviceState`. The device `name` and unavailability `reason` are
/// deliberately absent: neither may trigger the indicator.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct DeviceSnapshot {
    /// Linear volume (`1.0` == 100%), when known.
    pub volume: Option<f64>,
    /// Whether the device is muted; only meaningful when available.
    pub muted: bool,
    /// Whether volume/mute state could actually be read.
    pub available: bool,
}

impl DeviceSnapshot {
    /// An available snapshot; the common path from `audio::DeviceState`.
    pub fn available(volume: Option<f64>, muted: bool) -> Self {
        Self {
            volume,
            muted,
            available: true,
        }
    }
}

/// Canonical form for change detection: an unavailable device's `volume`
/// and `muted` are meaningless (`DeviceState::unavailable` zeroes them),
/// so they collapse to one canonical snapshot whatever a producer left in
/// those fields.
fn normalize(snap: DeviceSnapshot) -> DeviceSnapshot {
    if snap.available {
        snap
    } else {
        DeviceSnapshot {
            volume: None,
            muted: false,
            available: false,
        }
    }
}

/// One shared indicator with per-device memory. The last accepted change
/// wins: a later change to another device replaces what is shown and
/// restarts the window.
#[derive(Debug, Default)]
pub struct Osd {
    /// Currently shown indicator; `None` while hidden.
    shown: Option<OsdKind>,
    /// Last accepted snapshot per device, for change detection. `None`
    /// until the device's first observation (its silent baseline).
    seen: [Option<DeviceSnapshot>; 2],
    /// First brightness value observed; the silent startup baseline.
    seen_brightness: Option<f32>,
    /// Monotonic anchor of the last accepted change; the window deadline is
    /// `last_change + OSD_VISIBLE` (the `ReloadDebounce` shape).
    last_change: Option<Instant>,
}

impl Osd {
    /// A hidden OSD with no baselines yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one audio device snapshot, normalized first. Returns whether
    /// the indicator (re)triggered: a real level/mute change was accepted,
    /// the window restarted.
    pub fn observe_device(
        &mut self,
        device: OsdDevice,
        snap: DeviceSnapshot,
        now: Instant,
    ) -> bool {
        let snap = normalize(snap);
        let slot = match device {
            OsdDevice::Output => 0,
            OsdDevice::Mic => 1,
        };
        let accepted = match self.seen[slot] {
            // First ever observation: silent startup baseline.
            None => false,
            // Identical snapshot — covers forced refreshes after `Refresh`
            // and `WriteFailed`: no retrigger, no window refresh.
            Some(prev) if prev == snap => false,
            // Availability transitions are not level/mute changes: a device
            // going away must not surface the zeroed/bogus-unmuted state it
            // leaves behind, and its return must not pop the OSD. Both
            // directions re-baseline silently (`StreamLost` → revive).
            Some(prev) if snap.available != prev.available => false,
            // A real change: both snapshots available, level or mute moved.
            Some(_) => true,
        };
        self.seen[slot] = Some(snap);
        if accepted {
            let kind = match device {
                OsdDevice::Output => OsdKind::Output {
                    volume: snap.volume,
                    muted: snap.muted,
                },
                OsdDevice::Mic => OsdKind::Mic {
                    volume: snap.volume,
                    muted: snap.muted,
                },
            };
            self.trigger(kind, now);
        }
        accepted
    }

    /// Feeds the shell's software brightness (percent). Returns whether the
    /// indicator (re)triggered. The first value observed is the silent
    /// startup baseline; equal values are duplicates.
    pub fn observe_brightness(&mut self, value: f32, now: Instant) -> bool {
        let accepted = match self.seen_brightness {
            None => false,
            Some(prev) => prev != value,
        };
        self.seen_brightness = Some(value);
        if accepted {
            self.trigger(OsdKind::Brightness { value }, now);
        }
        accepted
    }

    /// The indicator currently on screen, if any.
    pub fn active(&self) -> Option<OsdKind> {
        self.shown
    }

    /// Consumes one monotonic tick: hides the indicator exactly once, when
    /// the window since the last accepted change elapsed. Returns whether it
    /// just expired (the caller should close the overlay).
    pub fn tick(&mut self, now: Instant) -> bool {
        let Some(last) = self.last_change else {
            return false;
        };
        if now.saturating_duration_since(last) >= OSD_VISIBLE {
            self.shown = None;
            self.last_change = None;
            return true;
        }
        false
    }

    /// Shows `kind` and restarts the single expiry window.
    fn trigger(&mut self, kind: OsdKind, now: Instant) {
        self.shown = Some(kind);
        self.last_change = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Instant` anchored at "now" with offsets; the state machine never
    /// reads the clock itself, so tests stay deterministic.
    struct Clock(Instant);

    impl Clock {
        fn at(&self, ms: u64) -> Instant {
            self.0 + Duration::from_millis(ms)
        }
    }

    #[test]
    fn fresh_osd_is_silent_and_hidden() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        assert_eq!(osd.active(), None);
        assert!(!osd.tick(c.at(0)), "idle tick must not fire");
        assert_eq!(osd.active(), None);
    }

    #[test]
    fn first_snapshot_per_device_is_silent_baseline() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        assert!(!osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), false),
            c.at(0)
        ));
        assert!(!osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot::available(Some(0.8), true),
            c.at(10)
        ));
        assert_eq!(osd.active(), None, "baselines never show the OSD");
        assert!(!osd.tick(c.at(OSD_VISIBLE.as_millis() as u64 + 1)));
    }

    #[test]
    fn first_brightness_is_silent_baseline() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        assert!(
            !osd.observe_brightness(100.0, c.at(0)),
            "startup brightness must not pop the OSD"
        );
        assert_eq!(osd.active(), None);
    }

    #[test]
    fn volume_change_triggers_and_shows_output_kind() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), false),
            c.at(0),
        );
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.6), false),
            c.at(100)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(0.6),
                muted: false
            })
        );
        assert!(
            !osd.tick(c.at(100 + OSD_VISIBLE.as_millis() as u64 - 1)),
            "still inside the window"
        );
        assert!(
            osd.tick(c.at(100 + OSD_VISIBLE.as_millis() as u64)),
            "expires at the deadline"
        );
        assert_eq!(osd.active(), None);
        assert!(
            !osd.tick(c.at(100 + OSD_VISIBLE.as_millis() as u64 + 1)),
            "expiry fires exactly once"
        );
    }

    #[test]
    fn duplicate_snapshot_neither_retriggers_nor_refreshes_window() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        let snap = DeviceSnapshot::available(Some(0.5), false);
        osd.observe_device(OsdDevice::Output, snap, c.at(0));
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.6), false),
            c.at(0)
        ));
        // Forced refresh with identical state (panel open, write resync).
        assert!(!osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.6), false),
            c.at(1000)
        ));
        assert!(
            !osd.tick(c.at(1000)),
            "duplicate must not push the deadline out"
        );
        assert!(
            osd.tick(c.at(OSD_VISIBLE.as_millis() as u64)),
            "expires at 1.5s, not 2.5s"
        );
    }

    #[test]
    fn mute_and_unmute_trigger() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), false),
            c.at(0),
        );
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), true),
            c.at(10)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(0.5),
                muted: true
            })
        );
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), false),
            c.at(20)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(0.5),
                muted: false
            })
        );
    }

    #[test]
    fn output_boost_volume_is_preserved() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(1.0), false),
            c.at(0),
        );
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(1.5), false),
            c.at(10)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(1.5),
                muted: false
            })
        );
    }

    #[test]
    fn unknown_volume_is_a_change_when_it_appears() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot {
                volume: None,
                muted: false,
                available: true,
            },
            c.at(0),
        );
        assert!(osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot::available(Some(0.4), false),
            c.at(10)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Mic {
                volume: Some(0.4),
                muted: false
            })
        );
    }

    #[test]
    fn mic_level_and_mute_are_tracked_independently_of_output() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), false),
            c.at(0),
        );
        osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot::available(Some(0.8), true),
            c.at(10),
        );
        // A mic change replaces the shown indicator…
        assert!(osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot::available(Some(0.8), false),
            c.at(20)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Mic {
                volume: Some(0.8),
                muted: false
            })
        );
        // …and its window, without consuming the output's memory: the next
        // output change still triggers.
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.9), false),
            c.at(30)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(0.9),
                muted: false
            })
        );
    }

    #[test]
    fn device_loss_is_silent_and_normalizes_stale_fields() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot::available(Some(0.8), true),
            c.at(0),
        );
        // Unavailability may carry stale fields (a leftover level, or the
        // mute `DeviceState::unavailable` resets to false): none of that is
        // a real level/mute change, and the reset mute must not surface as
        // a bogus unmuted mic.
        let down_stale = DeviceSnapshot {
            volume: Some(0.8),
            muted: false,
            available: false,
        };
        assert!(
            !osd.observe_device(OsdDevice::Mic, down_stale, c.at(100)),
            "loss must be silent"
        );
        assert_eq!(osd.active(), None, "loss must not show a bogus unmuted mic");
        // Another unavailable snapshot with different stale fields: still
        // no change — all unavailable snapshots normalize to one form.
        let down_other = DeviceSnapshot {
            volume: Some(0.1),
            muted: true,
            available: false,
        };
        assert!(!osd.observe_device(OsdDevice::Mic, down_other, c.at(200)));
        assert_eq!(osd.active(), None);
        // StreamLost → refresh: original values come back, reconnection
        // baseline stays silent.
        assert!(!osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot::available(Some(0.8), true),
            c.at(300)
        ));
        // And the OSD is fully armed again for the next real change.
        assert!(osd.observe_device(
            OsdDevice::Mic,
            DeviceSnapshot::available(Some(0.9), true),
            c.at(400)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Mic {
                volume: Some(0.9),
                muted: true
            })
        );
    }

    #[test]
    fn unavailable_to_unavailable_is_not_a_change() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        let down = DeviceSnapshot {
            volume: None,
            muted: false,
            available: false,
        };
        // First observation (silent baseline), then repeated unavailable
        // snapshots whose only difference would be the `reason` string,
        // which the normalized snapshot deliberately drops.
        assert!(!osd.observe_device(OsdDevice::Mic, down, c.at(0)));
        assert!(!osd.observe_device(OsdDevice::Mic, down, c.at(100)));
        assert_eq!(osd.active(), None);
    }

    #[test]
    fn brightness_change_triggers_and_equal_value_is_duplicate() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_brightness(100.0, c.at(0));
        assert!(osd.observe_brightness(70.0, c.at(10)));
        assert_eq!(osd.active(), Some(OsdKind::Brightness { value: 70.0 }));
        // Slider quantized to the same 5% step: duplicate.
        assert!(!osd.observe_brightness(70.0, c.at(500)));
        assert!(
            !osd.tick(c.at(500)),
            "duplicate brightness must not refresh the window"
        );
        assert!(osd.tick(c.at(10 + OSD_VISIBLE.as_millis() as u64)));
        assert_eq!(osd.active(), None);
    }

    #[test]
    fn last_change_wins_and_restarts_the_single_window() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        // Output's silent baseline comes first, then a cross-device switch
        // to brightness.
        osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), false),
            c.at(0),
        );
        osd.observe_brightness(100.0, c.at(0));
        assert!(
            osd.observe_brightness(70.0, c.at(0)),
            "cross-device switch to brightness"
        );
        assert_eq!(osd.active(), Some(OsdKind::Brightness { value: 70.0 }));
        // Volume change 1.0s into the brightness window: switches the shown
        // kind and restarts the window from t=1000.
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.3), false),
            c.at(1000)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(0.3),
                muted: false
            })
        );
        assert!(!osd.tick(c.at(1000 + OSD_VISIBLE.as_millis() as u64 - 1)));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(0.3),
                muted: false
            })
        );
        assert!(
            osd.tick(c.at(1000 + OSD_VISIBLE.as_millis() as u64)),
            "single window, restarted deadline"
        );
        assert_eq!(osd.active(), None);
    }

    #[test]
    fn accepted_change_after_expiry_retriggers() {
        let c = Clock(Instant::now());
        let mut osd = Osd::new();
        osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.5), false),
            c.at(0),
        );
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.6), false),
            c.at(0)
        ));
        let ms = OSD_VISIBLE.as_millis() as u64;
        assert!(osd.tick(c.at(ms)));
        // A later real change (fresh window) must show again.
        assert!(osd.observe_device(
            OsdDevice::Output,
            DeviceSnapshot::available(Some(0.7), false),
            c.at(ms + 500)
        ));
        assert_eq!(
            osd.active(),
            Some(OsdKind::Output {
                volume: Some(0.7),
                muted: false
            })
        );
    }
}
