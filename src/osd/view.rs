//! F13 T2 — themed OSD indicator pixels for [`super::Osd`] snapshots.
//!
//! One compact pill in the bar's built-in Tokyo Night look, drawn with the
//! bar's existing vocabulary rather than a new design: island geometry
//! (fully-rounded pill), the audio glyphs from the bar's `render.rs`
//! (speaker, mic, slash-on-mute), the settings popup's meter (hover groove
//! + accent fill), and a right-aligned `{:.0}%` label. The sun is the only
//! new glyph, in the same stroke family as the bell/gear icons.
//!
//! Launcher view conventions: geometry is logical, `scale` multiplies into
//! device pixels at paint time, the launcher's text engine is reused
//! verbatim through `#[path]`, fills are opaque so painted pixels stay
//! assertable, and the bar's `render.rs` is never linked.

#[path = "../bin/oh-launcher/view/text.rs"]
#[allow(dead_code)] // engine subset: only `width`/`draw` are used here
mod text;

use super::OsdKind;
use tiny_skia::{Paint, Pixmap};

/// Straight-alpha RGBA color (launcher convention).
pub type Rgba = [u8; 4];

// Logical geometry constants (device pixels = logical * scale).
pub const OSD_WIDTH: f32 = 168.0;
pub const OSD_HEIGHT: f32 = 44.0;
/// Fully-rounded pill: the bar island's radius = height/2 shape.
const RADIUS: f32 = OSD_HEIGHT / 2.0;
/// Glyph center and scale: bar icons draw at ~16px units; 1.4× reads at
/// OSD distance without growing the pill.
const ICON_CX: f32 = 18.0;
const ICON_S: f32 = 1.4;
const METER_X: f32 = 44.0;
const METER_W: f32 = 76.0;
const METER_H: f32 = 6.0;
const METER_Y: f32 = (OSD_HEIGHT - METER_H) / 2.0;
/// Right label edge at the island's `text_padding` (14 logical px).
const PCT_RIGHT: f32 = OSD_WIDTH - 14.0;
const PCT_SIZE: f32 = 14.0;
/// Volume meter span: `OsdKind` volume is linear with 1.0 == 100% and a
/// wpctl boost capped at 1.5 — the meter shows the real 0..=150% range,
/// the label the exact percent.
const VOLUME_MAX: f64 = 1.5;

/// Theme tokens for the OSD; the defaults reproduce the bar's built-in
/// Tokyo Night look (`dim` pre-blended opaque, like the launcher's
/// `ViewStyle`, so glyph coverage blending stays exact).
#[derive(Clone, Debug)]
pub struct OsdStyle {
    pub bg: Rgba,
    pub fg: Rgba,
    pub accent: Rgba,
    pub hover: Rgba,
    /// Muted / unknown-level emphasis color (opaque).
    pub dim: Rgba,
    pub family: String,
    pub pct_size: f32,
}

impl Default for OsdStyle {
    fn default() -> Self {
        Self {
            bg: [0x1a, 0x1b, 0x26, 0xff],
            fg: [0xc0, 0xca, 0xf5, 0xff],
            accent: [0x7a, 0xa2, 0xf7, 0xff],
            hover: [0x2f, 0x33, 0x4d, 0xff],
            dim: [0x8b, 0x93, 0xae, 0xff],
            family: "Noto Sans".to_string(),
            pct_size: PCT_SIZE,
        }
    }
}

/// Stateless painter for one frame; [`super::Osd`] owns what shows and for
/// how long. T3 allocates the layer surface from [`OsdView::device_size`]
/// and repaints on every [`super::Osd::active`] change.
pub struct OsdView {
    style: OsdStyle,
    scale: f32,
    engine: text::TextEngine,
}

impl OsdView {
    /// A view in the default Tokyo Night style.
    // Consumed by the `osd_view` integration harness (tests/osd_view.rs
    // builds views at pinned scales); the binary only needs `new_with`.
    #[allow(dead_code)]
    pub fn new(scale: f32) -> OsdView {
        Self::new_with(OsdStyle::default(), scale)
    }

    /// Explicit style (custom themes, pinned tests).
    pub fn new_with(style: OsdStyle, scale: f32) -> OsdView {
        Self { style, scale, engine: text::TextEngine::new() }
    }

    /// Sets the output scale the next paint is rendered at.
    // Same harness-only surface as [`OsdView::new`].
    #[allow(dead_code)]
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// Device-pixel buffer size for the layer surface (fractional-scale
    /// friendly, rounds up).
    pub fn device_size(&self) -> (u32, u32) {
        ((OSD_WIDTH * self.scale).ceil() as u32, (OSD_HEIGHT * self.scale).ceil() as u32)
    }

    /// Renders one indicator over transparency; the corner arcs stay
    /// transparent so the wallpaper shows through.
    pub fn paint(&mut self, kind: OsdKind) -> Pixmap {
        let (w, h) = self.device_size();
        let mut pixmap = Pixmap::new(w, h).expect("OSD surface fits memory");
        let s = self.scale;
        let style = self.style.clone();
        fill_rounded(&mut pixmap, 0.0, 0.0, w as f32, h as f32, RADIUS * s, style.bg);

        // Icon: the bar's speaker/mic glyphs (slash-on-mute included), a
        // sun for the shell's software brightness.
        let (cx, cy, g) = (ICON_CX * s, OSD_HEIGHT / 2.0 * s, ICON_S * s);
        match kind {
            OsdKind::Output { volume, muted } => {
                draw_speaker_icon(&mut pixmap, cx, cy, g, style.fg, volume, muted)
            }
            OsdKind::Mic { muted, .. } => draw_mic_icon(&mut pixmap, cx, cy, g, style.fg, muted),
            OsdKind::Brightness { .. } => draw_sun_icon(&mut pixmap, cx, cy, g, style.fg),
        }

        // Level over the kind's real range; muted and unknown levels drop
        // the accent for `dim` so the state stays explicit.
        let (level, muted) = match kind {
            OsdKind::Output { volume, muted } | OsdKind::Mic { volume, muted } => {
                (volume.map(|v| (v / VOLUME_MAX).clamp(0.0, 1.0) as f32), muted)
            }
            OsdKind::Brightness { value } => (Some((value / 100.0).clamp(0.0, 1.0)), false),
        };
        let (fill, label_color) =
            if muted || level.is_none() { (style.dim, style.dim) } else { (style.accent, style.fg) };
        fill_rounded(&mut pixmap, METER_X * s, METER_Y * s, METER_W * s, METER_H * s, 2.0 * s, style.hover);
        if let Some(frac) = level.filter(|frac| *frac > 0.0) {
            fill_rounded(&mut pixmap, METER_X * s, METER_Y * s, METER_W * frac * s, METER_H * s, 2.0 * s, fill);
        }

        // Right-aligned percentage; "—" placeholder instead of a misleading
        // 0% when no level is known.
        let label = match kind {
            OsdKind::Output { volume, .. } | OsdKind::Mic { volume, .. } => volume
                .map(|v| format!("{:.0}%", (v * 100.0).round()))
                .unwrap_or_else(|| "—".to_string()),
            OsdKind::Brightness { value } => format!("{:.0}%", value),
        };
        let spec = text::TextSpec {
            size: style.pct_size,
            line_height: (style.pct_size * 1.3).round(),
            family: &style.family,
        };
        let label_w = self.engine.width(&label, spec, s);
        let x = (PCT_RIGHT - label_w / s).max(METER_X + METER_W) * s;
        let y = ((OSD_HEIGHT - spec.line_height) / 2.0) * s;
        self.engine.draw(&mut pixmap, &label, x, y, spec, s, label_color);
        pixmap
    }
}

// --- shape helpers (the launcher view's, verbatim geometry) -----------------

/// Rounded-rect path (cubic corner constant for a circular quadrant).
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    const K: f32 = 0.552_284_75;
    let k = r * K;
    let (x0, y0, x1, y1) = (x, y, x + w, y + h);
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(x0 + r, y0);
    pb.line_to(x1 - r, y0);
    pb.cubic_to(x1 - r + k, y0, x1, y0 + r - k, x1, y0 + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x0 + r, y1);
    pb.cubic_to(x0 + r - k, y1, x0, y1 - r + k, x0, y1 - r);
    pb.line_to(x0, y0 + r);
    pb.cubic_to(x0, y0 + r - k, x0 + r - k, y0, x0 + r, y0);
    pb.close();
    pb.finish()
}

fn fill_rounded(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Rgba) {
    let Some(path) = rounded_rect(x, y, w, h, r) else { return };
    pixmap.fill_path(
        &path,
        &solid_paint(color),
        tiny_skia::FillRule::Winding,
        tiny_skia::Transform::identity(),
        None,
    );
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Rgba) {
    let mut pb = tiny_skia::PathBuilder::new();
    pb.push_circle(cx, cy, r);
    let Some(path) = pb.finish() else { return };
    pixmap.fill_path(
        &path,
        &solid_paint(color),
        tiny_skia::FillRule::Winding,
        tiny_skia::Transform::identity(),
        None,
    );
}

/// Round-capped polyline stroke; points in device pixels.
fn stroke_polyline(pixmap: &mut Pixmap, pts: &[(f32, f32)], width: f32, color: Rgba) {
    if pts.len() < 2 {
        return;
    }
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for p in &pts[1..] {
        pb.line_to(p.0, p.1);
    }
    let Some(path) = pb.finish() else { return };
    let stroke = tiny_skia::Stroke {
        width,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..tiny_skia::Stroke::default()
    };
    pixmap.stroke_path(&path, &solid_paint(color), &stroke, tiny_skia::Transform::identity(), None);
}

/// Circular arc stroke (degrees, clockwise from +x axis, like canvas).
fn stroke_arc(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, start_deg: f32, end_deg: f32, width: f32, color: Rgba) {
    let steps = (((end_deg - start_deg).abs() / 8.0).ceil() as usize).max(2);
    let pts: Vec<(f32, f32)> = (0..=steps)
        .map(|i| {
            let t = start_deg + (end_deg - start_deg) * (i as f32 / steps as f32);
            let rad = t.to_radians();
            (cx + r * rad.cos(), cy + r * rad.sin())
        })
        .collect();
    stroke_polyline(pixmap, &pts, width, color);
}

fn solid_paint(color: Rgba) -> Paint<'static> {
    Paint {
        shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..Paint::default()
    }
}

// --- glyphs (the bar audio chips' geometry, from src/render.rs) -------------

/// Speaker glyph — driver box + right-facing cone; sound waves track
/// volume (none at 0% or muted, one below half, two at half or more).
/// Muted replaces the waves with a diagonal slash.
fn draw_speaker_icon(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: Rgba, volume: Option<f64>, muted: bool) {
    let w = 2.0 * s;
    fill_rounded(pixmap, cx - 7.0 * s, cy - 3.5 * s, 3.5 * s, 7.0 * s, 1.2 * s, color);
    stroke_polyline(pixmap, &[(cx - 3.5 * s, cy - 3.5 * s), (cx - 0.5 * s, cy - 6.5 * s)], w, color);
    stroke_polyline(pixmap, &[(cx - 3.5 * s, cy + 3.5 * s), (cx - 0.5 * s, cy + 6.5 * s)], w, color);
    stroke_polyline(pixmap, &[(cx - 0.5 * s, cy - 6.5 * s), (cx - 0.5 * s, cy + 6.5 * s)], w, color);
    if muted {
        stroke_polyline(pixmap, &[(cx - 7.0 * s, cy - 7.0 * s), (cx + 7.0 * s, cy + 7.0 * s)], 2.2 * s, color);
        return;
    }
    // Waves fan out right of the cone mouth, scaled with volume.
    let waves = match volume.unwrap_or(0.0) {
        v if v <= 0.0 => 0,
        v if v < 0.5 => 1,
        _ => 2,
    };
    let mouth_cx = cx - 0.5 * s;
    if waves >= 1 {
        stroke_arc(pixmap, mouth_cx, cy, 3.5 * s, -50.0, 50.0, w, color);
    }
    if waves >= 2 {
        stroke_arc(pixmap, mouth_cx, cy, 6.5 * s, -50.0, 50.0, w, color);
    }
}

/// Microphone glyph — capsule, cradle arc, stem and base; muted draws a
/// diagonal slash across it. The level lives on the meter, not the glyph
/// (the bar chip's convention).
fn draw_mic_icon(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: Rgba, muted: bool) {
    let w = 2.0 * s;
    fill_rounded(pixmap, cx - 2.0 * s, cy - 7.0 * s, 4.0 * s, 8.0 * s, 2.0 * s, color);
    stroke_arc(pixmap, cx, cy + 0.5 * s, 4.5 * s, 0.0, 180.0, w, color);
    stroke_polyline(pixmap, &[(cx, cy + 5.0 * s), (cx, cy + 7.0 * s)], w, color);
    stroke_polyline(pixmap, &[(cx - 3.5 * s, cy + 7.0 * s), (cx + 3.5 * s, cy + 7.0 * s)], w, color);
    if muted {
        stroke_polyline(pixmap, &[(cx - 7.0 * s, cy - 7.0 * s), (cx + 7.0 * s, cy + 7.0 * s)], 2.2 * s, color);
    }
}

/// Sun glyph for brightness — disc + eight rays in the bell/gear stroke
/// family (no bar precedent: gammastep brightness had no icon until now).
fn draw_sun_icon(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: Rgba) {
    fill_circle(pixmap, cx, cy, 3.5 * s, color);
    let w = 2.0 * s;
    for i in 0..8 {
        let (sin, cos) = (i as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
        stroke_polyline(
            pixmap,
            &[(cx + cos * 5.5 * s, cy + sin * 5.5 * s), (cx + cos * 8.0 * s, cy + sin * 8.0 * s)],
            w,
            color,
        );
    }
}
