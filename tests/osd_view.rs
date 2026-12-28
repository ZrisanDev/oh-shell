//! F13 T2 integration harness for the OSD's themed indicator view.
//!
//! Mirrors the planned T3 wiring — `src/main.rs` will declare
//! `#[path] mod osd;` the same way — so `osd::view` (which reuses the
//! launcher's text engine verbatim through `#[path]`) resolves identically
//! in the binary and here. Run with `cargo test --test osd_view`.
//!
//! Assertions sample real pixels: theme colors, meter fractions, glyph
//! distinctness, the explicit mute slash, and HiDPI device-pixel scaling.
//! Samples are given in logical pixels and mapped by the paint scale, so
//! one test body covers every scale.

#[path = "../src/osd.rs"]
mod osd;

use osd::view::{OsdStyle, OsdView, OSD_HEIGHT, OSD_WIDTH};
use osd::OsdKind;

// Tokyo Night, the bar's built-in look (Theme::tokyo_night / launcher
// ViewStyle defaults).
const BG: [u8; 4] = [0x1a, 0x1b, 0x26, 0xff];
const FG: [u8; 4] = [0xc0, 0xca, 0xf5, 0xff];
const ACCENT: [u8; 4] = [0x7a, 0xa2, 0xf7, 0xff];
const HOVER: [u8; 4] = [0x2f, 0x33, 0x4d, 0xff];
const DIM: [u8; 4] = [0x8b, 0x93, 0xae, 0xff];

// Logical geometry the samples are derived from (view.rs constants).
const ICON: [f32; 4] = [2.0, 6.0, 32.0, 32.0]; // glyph zone around cx 18
const LABEL: [f32; 4] = [120.0, 12.0, 36.0, 22.0]; // right-aligned NN%

fn osd_view(scale: f32) -> OsdView {
    OsdView::new(scale)
}

fn near(a: [u8; 4], b: [u8; 4], tol: u8) -> bool {
    (0..4).all(|i| a[i].abs_diff(b[i]) <= tol)
}

fn at(pixmap: &tiny_skia::Pixmap, scale: f32, x: f32, y: f32) -> [u8; 4] {
    let pixel = pixmap
        .pixel((x * scale) as u32, (y * scale) as u32)
        .expect("sample in bounds");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
}

/// Count pixels in a logical-px rect differing from `base` by > `tol`.
fn count_diff(pixmap: &tiny_skia::Pixmap, scale: f32, rect: [f32; 4], base: [u8; 4], tol: u8) -> usize {
    let [rx, ry, rw, rh] = rect;
    let (mut count, x1, y1) = (0usize, ((rx + rw) * scale) as u32, ((ry + rh) * scale) as u32);
    for y in (ry * scale) as u32..y1.min(pixmap.height()) {
        for x in (rx * scale) as u32..x1.min(pixmap.width()) {
            if let Some(pixel) = pixmap.pixel(x, y) {
                let c = [pixel.red(), pixel.green(), pixel.blue()];
                if (0..3).any(|i| c[i].abs_diff(base[i]) > tol) {
                    count += 1;
                }
            }
        }
    }
    count
}

/// Count pixels in a logical-px rect where two same-size pixmaps differ.
fn diff_count(a: &tiny_skia::Pixmap, b: &tiny_skia::Pixmap, scale: f32, rect: [f32; 4], tol: u8) -> usize {
    let [rx, ry, rw, rh] = rect;
    let (mut count, x1, y1) = (0usize, ((rx + rw) * scale) as u32, ((ry + rh) * scale) as u32);
    for y in (ry * scale) as u32..y1.min(a.height()) {
        for x in (rx * scale) as u32..x1.min(a.width()) {
            let (pa, pb) = (a.pixel(x, y), b.pixel(x, y));
            if let (Some(pa), Some(pb)) = (pa, pb) {
                if (0..3).any(|i| [pa.red(), pa.green(), pa.blue()][i]
                    .abs_diff([pb.red(), pb.green(), pb.blue()][i])
                    > tol)
                {
                    count += 1;
                }
            }
        }
    }
    count
}

// ---------------------------------------------------------------------------
// Surface and theme.
// ---------------------------------------------------------------------------

#[test]
fn default_style_is_the_bar_tokyo_night() {
    let style = OsdStyle::default();
    assert_eq!(style.bg, BG);
    assert_eq!(style.fg, FG);
    assert_eq!(style.accent, ACCENT);
    assert_eq!(style.hover, HOVER);
    assert_eq!(style.dim, DIM);
}

#[test]
fn surface_size_follows_scale_and_paint_fills_the_pill() {
    let mut v = osd_view(1.0);
    assert_eq!(v.device_size(), (OSD_WIDTH as u32, OSD_HEIGHT as u32));
    v.set_scale(2.0);
    assert_eq!(v.device_size(), ((OSD_WIDTH * 2.0) as u32, (OSD_HEIGHT * 2.0) as u32));
    v.set_scale(1.25);
    assert_eq!(
        v.device_size(),
        ((OSD_WIDTH * 1.25).ceil() as u32, (OSD_HEIGHT * 1.25).ceil() as u32),
        "fractional scale rounds up to whole device pixels"
    );

    // Paint matches the device size; the rounded corner leaves transparent
    // pixels outside the pill, the interior gap between icon and meter is
    // opaque bar bg.
    let mut v = osd_view(1.0);
    let pixmap = v.paint(OsdKind::Brightness { value: 50.0 });
    assert_eq!((pixmap.width(), pixmap.height()), (OSD_WIDTH as u32, OSD_HEIGHT as u32));
    assert_eq!(at(&pixmap, 1.0, 0.0, 0.0)[3], 0, "corner stays transparent");
    assert!(
        near(at(&pixmap, 1.0, 40.0, 22.0), BG, 8),
        "gap between zones is the pill bg"
    );
}

// ---------------------------------------------------------------------------
// Meter and label.
// ---------------------------------------------------------------------------

#[test]
fn output_meter_tracks_the_real_volume_scale() {
    let mut v = osd_view(1.0);
    let pixmap = v.paint(OsdKind::Output { volume: Some(0.75), muted: false });
    // Linear 1.0 == 100% over a 0..=150% boost range: 0.75 → half fill.
    assert!(near(at(&pixmap, 1.0, 60.0, 22.0), ACCENT, 8), "filled part is accent");
    assert!(near(at(&pixmap, 1.0, 100.0, 22.0), HOVER, 8), "empty part is the groove");

    // Boost extends the fill; beyond the 1.5 cap it clamps to full.
    let full = v.paint(OsdKind::Output { volume: Some(1.5), muted: false });
    assert!(near(at(&full, 1.0, 116.0, 22.0), ACCENT, 8), "1.5 fills to the end");
    let over = v.paint(OsdKind::Output { volume: Some(2.0), muted: false });
    assert!(near(at(&over, 1.0, 116.0, 22.0), ACCENT, 8), ">1.5 clamps full");
}

#[test]
fn brightness_meter_uses_the_zero_to_hundred_range() {
    let mut v = osd_view(1.0);
    let pixmap = v.paint(OsdKind::Brightness { value: 40.0 });
    // 40% of 76px = 30.4px → accent at 60, groove past 74.
    assert!(near(at(&pixmap, 1.0, 60.0, 22.0), ACCENT, 8));
    assert!(near(at(&pixmap, 1.0, 100.0, 22.0), HOVER, 8));
    assert!(count_diff(&pixmap, 1.0, LABEL, BG, 24) > 40, "40% label drawn");
}

#[test]
fn label_text_is_rendered_in_the_theme_foreground() {
    let mut v = osd_view(1.0);
    let pixmap = v.paint(OsdKind::Output { volume: Some(0.75), muted: false });
    assert!(count_diff(&pixmap, 1.0, LABEL, BG, 24) > 40, "75% label drawn");
}

#[test]
fn unknown_volume_leaves_the_meter_empty_with_a_placeholder() {
    let mut v = osd_view(1.0);
    let pixmap = v.paint(OsdKind::Mic { volume: None, muted: false });
    assert!(near(at(&pixmap, 1.0, 60.0, 22.0), HOVER, 8), "no fill when level unknown");
    assert_eq!(
        count_diff(&pixmap, 1.0, [46.0, 20.0, 72.0, 4.0], HOVER, 24),
        0,
        "meter interior holds only the groove (corners antialias)") ;
    assert!(count_diff(&pixmap, 1.0, LABEL, BG, 24) > 0, "placeholder label drawn");
}

// ---------------------------------------------------------------------------
// Explicit mute and glyph distinctness.
// ---------------------------------------------------------------------------

#[test]
fn muted_output_shows_the_explicit_slash_and_dims_the_meter() {
    let mut v = osd_view(1.0);
    let loud = v.paint(OsdKind::Output { volume: Some(0.75), muted: false });
    let muted = v.paint(OsdKind::Output { volume: Some(0.75), muted: true });
    // Slash replaces the waves in the icon zone.
    assert!(
        diff_count(&loud, &muted, 1.0, ICON, 24) > 40,
        "mute changes the glyph zone"
    );
    // The meter keeps the level but loses the accent: muted is drawn dim.
    assert!(near(at(&muted, 1.0, 60.0, 22.0), DIM, 8), "muted fill is dim, not accent");
    assert!(near(at(&muted, 1.0, 100.0, 22.0), HOVER, 8));
}

#[test]
fn speaker_mic_and_sun_glyphs_are_mutually_distinct() {
    let mut v = osd_view(1.0);
    let output = v.paint(OsdKind::Output { volume: Some(0.5), muted: false });
    let mic = v.paint(OsdKind::Mic { volume: Some(0.5), muted: false });
    let sun = v.paint(OsdKind::Brightness { value: 50.0 });
    assert!(diff_count(&output, &mic, 1.0, ICON, 24) > 40, "speaker ≠ mic");
    assert!(diff_count(&output, &sun, 1.0, ICON, 24) > 40, "speaker ≠ sun");
    assert!(diff_count(&mic, &sun, 1.0, ICON, 24) > 40, "mic ≠ sun");
}

// ---------------------------------------------------------------------------
// Caelestia Ink (F14 T1): the light paper-and-ink palette end to end.
// ---------------------------------------------------------------------------

/// Verified upstream: crabshell desktops/caelestia-ink/src/theme.rs.
const INK_BG: [u8; 4] = [0xfc, 0xf5, 0xf3, 0xff];
const INK_FG: [u8; 4] = [0x25, 0x1b, 0x1a, 0xff];
const INK_ACCENT: [u8; 4] = [0x8a, 0x41, 0x36, 0xff];
const INK_HOVER: [u8; 4] = [0xf1, 0xdc, 0xd8, 0xff];
const INK_MUTED: [u8; 4] = [0x76, 0x62, 0x5f, 0xff];

fn ink_style() -> OsdStyle {
    OsdStyle {
        bg: INK_BG,
        fg: INK_FG,
        accent: INK_ACCENT,
        hover: INK_HOVER,
        dim: INK_MUTED,
        family: "Noto Sans".to_string(),
        pct_size: 14.0,
    }
}

#[test]
fn caelestia_ink_palette_renders_readable_contrast() {
    let mut v = OsdView::new_with(ink_style(), 1.0);
    let pixmap = v.paint(OsdKind::Output { volume: Some(0.75), muted: false });
    assert!(near(at(&pixmap, 1.0, 40.0, 22.0), INK_BG, 8), "pill surface is ink paper");
    assert!(near(at(&pixmap, 1.0, 60.0, 22.0), INK_ACCENT, 8), "fill is the ink accent");
    assert!(near(at(&pixmap, 1.0, 100.0, 22.0), INK_HOVER, 8), "groove reads on paper");
    assert!(count_diff(&pixmap, 1.0, LABEL, INK_BG, 24) > 40, "75% label drawn in ink");

    // Muted state: the meter keeps the level but swaps accent for the muted
    // ink — readable on paper (every channel well clear of the surface).
    let muted = v.paint(OsdKind::Output { volume: Some(0.75), muted: true });
    assert!(near(at(&muted, 1.0, 60.0, 22.0), INK_MUTED, 8), "muted fill is muted ink");
    for i in 0..3 {
        let delta = (INK_MUTED[i] as i32 - INK_BG[i] as i32).abs();
        assert!(delta >= 32, "muted ink stays readable on paper (channel {i}: {delta})");
    }
    assert!(near(at(&muted, 1.0, 100.0, 22.0), INK_HOVER, 8));
}

// ---------------------------------------------------------------------------
// HiDPI.
// ---------------------------------------------------------------------------

#[test]
fn hidpi_paint_renders_whole_device_pixels() {
    let scale = 2.0;
    let mut v = osd_view(scale);
    let pixmap = v.paint(OsdKind::Output { volume: Some(0.75), muted: false });
    assert_eq!(
        (pixmap.width(), pixmap.height()),
        ((OSD_WIDTH * scale) as u32, (OSD_HEIGHT * scale) as u32)
    );
    // Same logical samples land on scaled device pixels.
    assert!(near(at(&pixmap, scale, 60.0, 22.0), ACCENT, 8), "meter fill at 2x");
    assert!(near(at(&pixmap, scale, 100.0, 22.0), HOVER, 8), "groove at 2x");
    assert_eq!(at(&pixmap, scale, 0.0, 0.0)[3], 0, "corner transparent at 2x");
    assert!(count_diff(&pixmap, scale, LABEL, BG, 24) > 40, "label drawn at 2x");
}
