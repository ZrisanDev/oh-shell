//! Software rendering for the spike bar: tiny-skia canvas + cosmic-text
//! layout, rasterized into an shm-mapped canvas.
//!
//! Visual target: the user's running quickshell config — a transparent top
//! bar with a centered island cluster (workspaces | focused app | hora·fecha)
//! in Tokyo Night colors, plus the control-center popout under the hora
//! island. Text is rasterized through FreeType with light hinting
//! (crate::raster) — the Qt/GTK methodology — with a swash fallback. This
//! module is free of Wayland code so drawing primitives, layout and hit
//! rects can be unit tested without a compositor.

use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping, SwashCache};
use tiny_skia::{Color, Paint, PathBuilder, Pixmap};

use crate::raster::HintedRaster;

/// Tokyo Night palette used by the quickshell config (RGBA, opaque).
#[derive(Clone, Copy)]
pub struct Colors {
    pub bg: [u8; 4],
    pub fg: [u8; 4],
    pub accent: [u8; 4],
    pub hover: [u8; 4],
}

pub const TOKYO_NIGHT: Colors = Colors {
    bg: [26, 27, 38, 255],        // #1a1b26
    fg: [192, 202, 245, 255],     // #c0caf5
    accent: [122, 162, 247, 255], // #7aa2f7
    hover: [47, 51, 77, 255],     // #2f334d
};

/// Geometry copied from the quickshell shell.qml (logical pixels).
pub const BAR_HEIGHT: u32 = 40;
const ISLAND_Y: f32 = 5.0;
const ISLAND_H: f32 = 30.0;
const ISLAND_SPACING: f32 = 10.0;
const PILL_RADIUS: f32 = 15.0;
const WS_PILL_PAD: f32 = 10.0;
const TEXT_PILL_PAD: f32 = 14.0;
const CHIP_W: f32 = 26.0;
const CHIP_H: f32 = 20.0;
const CHIP_RADIUS: f32 = 10.0;
const CHIP_GAP: f32 = 4.0;
const TEXT_SIZE: f32 = 12.0;
const TEXT_LINE: f32 = 16.0;
/// Matches the Qt/fontconfig default (quickshell's font). cosmic-text's
/// fontdb does not resolve generic families via fontconfig and falls back to
/// a wider default font, which changes metrics and blurs at 12px.
const TEXT_FAMILY: &str = "Noto Sans";

/// Control-center popout geometry (shell.qml `pop` + ColumnLayout).
pub const BAR_HEIGHT_POPUP: u32 = 166;
const POPUP_W: f32 = 238.0;
const POPUP_H: f32 = 108.0;
const POPUP_Y: f32 = 48.0;
const POPUP_RADIUS: f32 = 16.0;
const POPUP_MARGIN: f32 = 12.0;
const POPUP_ROW_H: f32 = 20.0;
const POPUP_ROW_SPACING: f32 = 10.0;
const PCT_COLUMN: f32 = 36.0;
const BUTTON_SIZE: f32 = 46.0;
const BUTTON_SPACING: f32 = 10.0;
const SLIDER_MIN: f32 = 20.0;
const SLIDER_MAX: f32 = 100.0;

/// Reboot/power icon colors from the quickshell action model.
const REBOOT_COLOR: [u8; 4] = [224, 175, 104, 255]; // #e0af68
const POWER_COLOR: [u8; 4] = [247, 118, 142, 255]; // #f7768e

/// What the bar shows this frame; computed by main from live data.
pub struct BarModel {
    /// One chip per workspace of the bar's output.
    pub workspaces: Vec<WsChip>,
    /// Capitalized app_id of the focused window; empty hides the island.
    pub focused_app: String,
    /// "HH:mm"
    pub time_text: String,
    /// "lun 25 dic"
    pub date_text: String,
    /// Control-center popout state.
    pub popup_open: bool,
    /// Brightness percentage (20..=100, step 5).
    pub brightness: f32,
    /// Pointer feedback for hover borders/rings.
    pub hover_hora: bool,
    pub hover_button: Option<usize>,
}

pub struct WsChip {
    pub label: String,
    pub focused: bool,
}

/// Rect in logical pixels: (x, y, w, h).
pub type Rect = (f32, f32, f32, f32);

pub fn rect_contains(r: Rect, px: f32, py: f32) -> bool {
    px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
}

/// Hit-test layout produced by every draw; main keeps it for pointer input.
#[derive(Clone, Debug)]
pub struct BarLayout {
    pub ws_pill: Rect,
    pub app_pill: Option<Rect>,
    /// The hora·fecha island — click target for the popout.
    pub time_pill: Rect,
    pub popup: Option<PopupLayout>,
}

#[derive(Clone, Copy, Debug)]
pub struct PopupLayout {
    pub rect: Rect,
    /// Slider groove (track) rect.
    pub groove: Rect,
    pub handle_cx: f32,
    pub handle_cy: f32,
    pub handle_r: f32,
    pub buttons: [Rect; 4],
}

impl PopupLayout {
    /// Slider value (20..=100, snapped to 5) for a pointer x position.
    pub fn slider_value_at(&self, px: f32) -> f32 {
        let frac =
            ((px - self.groove.0) / self.groove.2).clamp(0.0, 1.0);
        let raw = SLIDER_MIN + frac * (SLIDER_MAX - SLIDER_MIN);
        (raw / 5.0).round() * 5.0
    }

    pub fn button_at(&self, px: f32, py: f32) -> Option<usize> {
        self.buttons.iter().position(|b| rect_contains(*b, px, py))
    }
}

/// Shared text machinery: cosmic-text layout + FreeType hinted raster
/// (swash as fallback for fonts FreeType cannot load from a file).
pub struct TextEngine {
    font_system: FontSystem,
    swash: SwashCache,
    db: cosmic_text::fontdb::Database,
    raster: Option<HintedRaster>,
}

impl TextEngine {
    pub fn new() -> Self {
        let font_system = FontSystem::new();
        let db = font_system.db().clone();
        let raster = HintedRaster::new().ok();
        Self { font_system, swash: SwashCache::new(), db, raster }
    }

    /// Width of `text` laid out at the island text size in buffer pixels.
    fn measure(&mut self, text: &str, scale: f32) -> f32 {
        let attrs = Attrs::new().family(cosmic_text::Family::Name(TEXT_FAMILY));
        let mut buffer = Buffer::new(
            &mut self.font_system,
            Metrics::new(TEXT_SIZE * scale, TEXT_LINE * scale),
        );
        buffer.set_text(text, &attrs, Shaping::Basic, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer.layout_runs().next().map_or(0.0, |run| run.line_w)
    }

    /// Draws `text` with its line box starting at (`x`, `y_top`) in buffer
    /// pixels, alpha-blended over whatever is already on the canvas.
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y_top: f32,
        scale: f32,
        color: [u8; 4],
    ) {
        let attrs = Attrs::new().family(cosmic_text::Family::Name(TEXT_FAMILY));
        let mut buffer = Buffer::new(
            &mut self.font_system,
            Metrics::new(TEXT_SIZE * scale, TEXT_LINE * scale),
        );
        buffer.set_text(text, &attrs, Shaping::Basic, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let width = pixmap.width();
        let height = pixmap.height();
        let mut canvas = pixmap.data_mut();
        let pixel_size = (TEXT_SIZE * scale).round() as u32;
        for run in buffer.layout_runs() {
            // Hinted rendering snaps to integer positions: round the baseline
            // once per run, like GTK/Qt do.
            let baseline = (y_top + run.line_y).round() as i32;
            for glyph in run.glyphs {
                let px = glyph.physical((x, 0.0), 1.0).x;

                // FreeType hinted path — the quickshell/GTK methodology.
                if let (Some(raster), Some(info)) =
                    (self.raster.as_mut(), self.db.face(glyph.font_id))
                {
                    let source = match &info.source {
                        cosmic_text::fontdb::Source::File(path) => Some(path),
                        cosmic_text::fontdb::Source::SharedFile(path, _) => Some(path),
                        cosmic_text::fontdb::Source::Binary(_) => None,
                    };
                    if let Some(path) = source {
                        if let Some(g) =
                            raster.glyph(path, info.index, glyph.glyph_id, pixel_size)
                        {
                            let ox = px + g.left;
                            let oy = baseline - g.top;
                            for row in 0..g.height {
                                let py = oy + row as i32;
                                if py < 0 || py >= height as i32 {
                                    continue;
                                }
                                for col in 0..g.width {
                                    let cxx = ox + col as i32;
                                    if cxx < 0 || cxx >= width as i32 {
                                        continue;
                                    }
                                    let coverage = g.coverage[row * g.width + col] as u32;
                                    if coverage == 0 {
                                        continue;
                                    }
                                    blend_pixel(
                                        &mut canvas,
                                        (cxx as u32, py as u32),
                                        width,
                                        color,
                                        coverage,
                                    );
                                }
                            }
                            continue;
                        }
                    }
                }

                // Swash fallback (unhinted outline rendering).
                let physical = glyph.physical((x, y_top + run.line_top), 1.0);
                let Some(image) = self.swash.get_image(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };
                if image.content != cosmic_text::SwashContent::Mask {
                    continue; // color glyphs out of spike scope
                }
                let place = &image.placement;
                for row in 0..place.height {
                    let py = physical.y + place.top as i32 + row as i32;
                    if py < 0 || py >= height as i32 {
                        continue;
                    }
                    for col in 0..place.width {
                        let px = physical.x + place.left as i32 + col as i32;
                        if px < 0 || px >= width as i32 {
                            continue;
                        }
                        let coverage = image.data[(row * place.width + col) as usize] as u32;
                        if coverage == 0 {
                            continue;
                        }
                        blend_pixel(&mut canvas, (px as u32, py as u32), width, color, coverage);
                    }
                }
            }
        }
    }
}

/// Blends one opaque-color pixel with `coverage` (0-255) over the canvas,
/// premultiplied-alpha correct.
fn blend_pixel(canvas: &mut [u8], pos: (u32, u32), width: u32, color: [u8; 4], coverage: u32) {
    let idx = ((pos.1 * width + pos.0) * 4) as usize;
    let a = coverage;
    let inv = 255 - a;
    for c in 0..3 {
        canvas[idx + c] = ((color[c] as u32 * a + canvas[idx + c] as u32 * inv) / 255) as u8;
    }
    canvas[idx + 3] = ((255 * a + canvas[idx + 3] as u32 * inv) / 255) as u8;
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    // Cubic corner constant for a circular quadrant.
    const K: f32 = 0.552_284_75;
    let k = r * K;
    let (x0, y0) = (x, y);
    let (x1, y1) = (x + w, y + h);
    let mut pb = PathBuilder::new();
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

fn fill_rounded(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: [u8; 4]) {
    let Some(path) = rounded_rect(x, y, w, h, r) else { return };
    let paint = solid_paint(color);
    pixmap.fill_path(
        &path,
        &paint,
        tiny_skia::FillRule::Winding,
        tiny_skia::Transform::identity(),
        None,
    );
}

fn solid_paint(color: [u8; 4]) -> Paint<'static> {
    Paint {
        shader: tiny_skia::Shader::SolidColor(Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..Paint::default()
    }
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, r);
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// Strokes a polyline with round caps/joins; points in logical pixels.
fn stroke_polyline(pixmap: &mut Pixmap, pts: &[(f32, f32)], width: f32, color: [u8; 4]) {
    if pts.len() < 2 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for p in &pts[1..] {
        pb.line_to(p.0, p.1);
    }
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        let stroke = tiny_skia::Stroke {
            width,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..tiny_skia::Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }
}

/// Strokes a circular arc (degrees, clockwise from +x axis, like canvas).
fn stroke_arc(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    r: f32,
    start_deg: f32,
    end_deg: f32,
    width: f32,
    color: [u8; 4],
) {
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

fn fill_triangle(pixmap: &mut Pixmap, pts: [(f32, f32); 3], color: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    pb.line_to(pts[1].0, pts[1].1);
    pb.line_to(pts[2].0, pts[2].1);
    pb.close();
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// One island pill: bg fill + 1px border (accent when hovered, per QML).
fn draw_pill(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    colors: Colors,
    radius: f32,
    hovered: bool,
) {
    let border = if hovered { colors.accent } else { colors.hover };
    fill_rounded(pixmap, x, y, w, h, radius, border);
    fill_rounded(pixmap, x + 1.0, y + 1.0, w - 2.0, h - 2.0, radius - 1.0, colors.bg);
}

/// Computes every rect (logical px) for the frame, including the popout when
/// open. Draw order and hit-testing both use this.
fn layout_bar(
    bar_w: f32,
    engine: &mut TextEngine,
    model: &BarModel,
) -> BarLayout {
    let s = 1.0; // layout is computed in logical pixels
    let time_text = format!("{}  ·  {}", model.time_text, model.date_text);

    let ws_row_w =
        model.workspaces.len() as f32 * CHIP_W + model.workspaces.len().saturating_sub(1) as f32 * CHIP_GAP;
    let ws_pill_w = ws_row_w + WS_PILL_PAD * 2.0;
    let app_w = if model.focused_app.is_empty() {
        0.0
    } else {
        engine.measure(&model.focused_app, s) + TEXT_PILL_PAD * 2.0
    };
    let time_w = engine.measure(&time_text, s) + TEXT_PILL_PAD * 2.0;

    let island_count = 1.0 + f32::from(!model.focused_app.is_empty()) + 1.0;
    let total = ws_pill_w + app_w + time_w + ISLAND_SPACING * (island_count - 1.0);
    let mut x = ((bar_w - total) / 2.0).max(0.0);

    let ws_pill = (x, ISLAND_Y, ws_pill_w, ISLAND_H);
    x += ws_pill_w + ISLAND_SPACING;

    let app_pill = if !model.focused_app.is_empty() {
        let r = (x, ISLAND_Y, app_w, ISLAND_H);
        x += app_w + ISLAND_SPACING;
        Some(r)
    } else {
        None
    };

    let time_pill = (x, ISLAND_Y, time_w, ISLAND_H);

    let popup = if model.popup_open {
        Some(layout_popup(bar_w, engine, model, time_pill))
    } else {
        None
    };

    BarLayout { ws_pill, app_pill, time_pill, popup }
}

fn layout_popup(bar_w: f32, engine: &mut TextEngine, model: &BarModel, time_pill: Rect) -> PopupLayout {
    let x = (time_pill.0 + time_pill.2 / 2.0 - POPUP_W / 2.0)
        .clamp(8.0, (bar_w - POPUP_W - 8.0).max(8.0));
    let y = POPUP_Y;
    let rect = (x, y, POPUP_W, POPUP_H);

    // Row 1: "Brillo" | slider | "NN%" — margins 12, spacing 8/8, pct col 36.
    let content_y = y + POPUP_MARGIN;
    let brillo_w = engine.measure("Brillo", 1.0);
    let groove_x = x + POPUP_MARGIN + brillo_w + 8.0;
    let groove_w = POPUP_W - POPUP_MARGIN * 2.0 - brillo_w - 8.0 - 8.0 - PCT_COLUMN;
    let groove_y = content_y + (POPUP_ROW_H - 4.0) / 2.0;
    let groove = (groove_x, groove_y, groove_w, 4.0);
    let frac = ((model.brightness - SLIDER_MIN) / (SLIDER_MAX - SLIDER_MIN)).clamp(0.0, 1.0);
    let handle_cx = groove_x + groove_w * frac;
    let handle_cy = groove_y + 2.0;

    // Row 2: centered circular buttons.
    let row2_y = content_y + POPUP_ROW_H + POPUP_ROW_SPACING;
    let total_b = BUTTON_SIZE * 4.0 + BUTTON_SPACING * 3.0;
    let bx = x + (POPUP_W - total_b) / 2.0;
    let buttons = core::array::from_fn(|i| (bx + i as f32 * (BUTTON_SIZE + BUTTON_SPACING), row2_y, BUTTON_SIZE, BUTTON_SIZE));

    PopupLayout {
        rect,
        groove,
        handle_cx,
        handle_cy,
        handle_r: 8.0,
        buttons,
    }
}

/// Renders the full frame: transparent canvas, centered island cluster and
/// (when open) the control-center popout. Returns the hit-test layout.
pub fn draw_bar(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    colors: Colors,
    scale: f32,
) -> BarLayout {
    let s = scale;
    let layout = layout_bar(pixmap.width() as f32 / s, engine, model);

    // --- islands ---
    let (lx, ly, lw, lh) = layout.ws_pill;
    draw_pill(pixmap, lx * s, ly * s, lw * s, lh * s, colors, PILL_RADIUS * s, false);
    let chip_y = ly + (ISLAND_H - CHIP_H) / 2.0;
    let mut chip_x = lx + WS_PILL_PAD;
    for chip in &model.workspaces {
        if chip.focused {
            fill_rounded(pixmap, chip_x * s, chip_y * s, CHIP_W * s, CHIP_H * s, CHIP_RADIUS * s, colors.accent);
        }
        let label_w = engine.measure(&chip.label, s);
        let tx = (chip_x + (CHIP_W - label_w) / 2.0) * s;
        let ty = (chip_y + (CHIP_H - TEXT_LINE) / 2.0) * s;
        let color = if chip.focused { colors.bg } else { colors.fg };
        engine.draw_text(pixmap, &chip.label, tx, ty, s, color);
        chip_x += CHIP_W + CHIP_GAP;
    }

    if let Some((lx, ly, lw, lh)) = layout.app_pill {
        draw_pill(pixmap, lx * s, ly * s, lw * s, lh * s, colors, PILL_RADIUS * s, false);
        engine.draw_text(
            pixmap,
            &model.focused_app,
            (lx + TEXT_PILL_PAD) * s,
            (ly + (ISLAND_H - TEXT_LINE) / 2.0) * s,
            s,
            colors.fg,
        );
    }

    let (lx, ly, lw, lh) = layout.time_pill;
    draw_pill(pixmap, lx * s, ly * s, lw * s, lh * s, colors, PILL_RADIUS * s, model.hover_hora);
    let time_text = format!("{}  ·  {}", model.time_text, model.date_text);
    engine.draw_text(
        pixmap,
        &time_text,
        (lx + TEXT_PILL_PAD) * s,
        (ly + (ISLAND_H - TEXT_LINE) / 2.0) * s,
        s,
        colors.fg,
    );

    // --- popout ---
    if let Some(popup) = layout.popup {
        draw_popup(pixmap, engine, model, popup, colors, s);
    }

    layout
}

fn draw_popup(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    popup: PopupLayout,
    colors: Colors,
    s: f32,
) {
    let (px, py, pw, ph) = popup.rect;
    fill_rounded(pixmap, px * s, py * s, pw * s, ph * s, POPUP_RADIUS * s, colors.hover);
    fill_rounded(
        pixmap,
        (px + 1.0) * s,
        (py + 1.0) * s,
        (pw - 2.0) * s,
        (ph - 2.0) * s,
        (POPUP_RADIUS - 1.0) * s,
        colors.bg,
    );

    // Row 1: Brillo | slider | NN%
    let text_y = (py + POPUP_MARGIN + 2.0) * s;
    engine.draw_text(pixmap, "Brillo", (px + POPUP_MARGIN) * s, text_y, s, colors.fg);

    let (gx, gy, gw, gh) = popup.groove;
    fill_rounded(pixmap, gx * s, gy * s, gw * s, gh * s, 2.0 * s, colors.hover);
    let frac = ((model.brightness - SLIDER_MIN) / (SLIDER_MAX - SLIDER_MIN)).clamp(0.0, 1.0);
    if frac > 0.0 {
        fill_rounded(pixmap, gx * s, gy * s, gw * frac * s, gh * s, 2.0 * s, colors.accent);
    }
    fill_circle(pixmap, popup.handle_cx * s, popup.handle_cy * s, popup.handle_r * s, colors.fg);

    let pct = format!("{:.0}%", model.brightness);
    let pct_x = px + pw - POPUP_MARGIN - PCT_COLUMN;
    engine.draw_text(pixmap, &pct, pct_x * s, text_y, s, colors.fg);

    // Row 2: power buttons.
    let icons: [[u8; 4]; 4] = [colors.fg, colors.fg, REBOOT_COLOR, POWER_COLOR];
    for (i, (bx, by, bw, bh)) in popup.buttons.into_iter().enumerate() {
        let cx = (bx + bw / 2.0) * s;
        let cy = (by + bh / 2.0) * s;
        let r = (bw / 2.0 - 1.0) * s;
        fill_circle(pixmap, cx, cy, r, colors.hover);
        if model.hover_button == Some(i) {
            stroke_circle_outline(pixmap, cx, cy, r - 0.5 * s, 1.0 * s, colors.accent);
        }
        draw_power_icon(pixmap, i, cx, cy, s, icons[i], colors.hover);
    }
}

fn stroke_circle_outline(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, width: f32, color: [u8; 4]) {
    stroke_arc(pixmap, cx, cy, r, 0.0, 360.0, width, color);
}

/// Ports the quickshell Canvas icon drawings (2.2 round strokes).
fn draw_power_icon(
    pixmap: &mut Pixmap,
    index: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [u8; 4],
    cutout: [u8; 4],
) {
    let w = 2.2 * s;
    match index {
        0 => {
            // logout: door bracket + horizontal arrow line
            stroke_polyline(
                pixmap,
                &[
                    ((cx - 3.0) * s, (cy - 8.0) * s),
                    ((cx - 8.0) * s, (cy - 8.0) * s),
                    ((cx - 8.0) * s, (cy + 8.0) * s),
                    ((cx - 3.0) * s, (cy + 8.0) * s),
                ],
                w,
                color,
            );
            stroke_polyline(
                pixmap,
                &[((cx - 2.0) * s, cy * s), ((cx + 8.0) * s, cy * s)],
                w,
                color,
            );
        }
        1 => {
            // moon: filled circle with a cutout circle (crescent)
            fill_circle(pixmap, cx, cy, 9.0 * s, color);
            fill_circle(pixmap, (cx + 4.0) * s, (cy - 3.0) * s, 7.5 * s, cutout);
        }
        2 => {
            // reboot: 306° arc + filled arrowhead triangle
            stroke_arc(
                pixmap,
                cx,
                cy,
                8.0 * s,
                (1.5 * std::f32::consts::PI).to_degrees() + 34.38,
                (1.5 * std::f32::consts::PI).to_degrees() + 360.0 - 34.38,
                w,
                color,
            );
            fill_triangle(
                pixmap,
                [
                    ((cx + 9.0) * s, (cy - 9.0) * s),
                    ((cx + 3.5) * s, (cy - 8.0) * s),
                    ((cx + 7.0) * s, (cy - 3.0) * s),
                ],
                color,
            );
        }
        _ => {
            // power: arc with a top gap + vertical line
            stroke_arc(
                pixmap,
                cx,
                (cy + 2.0) * s,
                8.0 * s,
                (1.5 * std::f32::consts::PI).to_degrees() + 34.38,
                (1.5 * std::f32::consts::PI).to_degrees() + 360.0 - 34.38,
                w,
                color,
            );
            stroke_polyline(
                pixmap,
                &[((cx) * s, (cy - 10.0) * s), ((cx) * s, (cy - 1.0) * s)],
                w,
                color,
            );
        }
    }
}

/// Converts a premultiplied RGBA8 tiny-skia canvas into little-endian
/// ARGB8888 byte order (B, G, R, A) for wl_shm buffers. Alpha is preserved.
pub fn rgba_to_bgra(src: &[u8], dst: &mut [u8]) {
    assert_eq!(src.len(), dst.len(), "canvas sizes must match");
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn test_model() -> BarModel {
        BarModel {
            workspaces: vec![
                WsChip { label: "1".into(), focused: true },
                WsChip { label: "2".into(), focused: false },
            ],
            focused_app: String::new(),
            time_text: "10:30".into(),
            date_text: "lun 25 dic".into(),
            popup_open: false,
            brightness: 100.0,
            hover_hora: false,
            hover_button: None,
        }
    }

    #[test]
    fn rgba_to_bgra_swaps_channels_and_keeps_alpha() {
        let src = [1, 2, 3, 4, 200, 100, 50, 255, 10, 20, 30, 128];
        let mut dst = [0u8; 12];
        rgba_to_bgra(&src, &mut dst);
        assert_eq!(dst, [3, 2, 1, 4, 50, 100, 200, 255, 30, 20, 10, 128]);
    }

    #[test]
    fn draw_bar_keeps_empty_areas_transparent() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &test_model(), TOKYO_NIGHT, 1.0);

        // Cluster sane and centered.
        assert_eq!((layout.time_pill.1), 5.0);
        let centered_left = layout.ws_pill.0;
        let centered_right =
            400.0 - (layout.time_pill.0 + layout.time_pill.2);
        assert!(
            (centered_left - centered_right).abs() < 2.0,
            "not centered: ws {:?} time {:?}",
            layout.ws_pill,
            layout.time_pill
        );

        // Pill background present inside the time island.
        let inside = pixmap
            .pixel((layout.time_pill.0 + layout.time_pill.2 - 10.0) as u32, (layout.time_pill.1 + 15.0) as u32)
            .expect("pixel");
        assert_eq!([inside.red(), inside.green(), inside.blue(), inside.alpha()], TOKYO_NIGHT.bg);

        // Far-left canvas stays fully transparent (no bar background fill).
        let corner = pixmap.pixel(2, 2).expect("pixel");
        assert_eq!(corner.alpha(), 0, "bar background must be transparent");
    }

    #[test]
    fn draw_bar_draws_focused_chip_with_accent() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &test_model(), TOKYO_NIGHT, 1.0);

        // Solid accent inside the chip, clear of corners and the glyph.
        let chip_x = layout.ws_pill.0 + WS_PILL_PAD;
        let chip_y = layout.ws_pill.1 + (ISLAND_H - CHIP_H) / 2.0;
        let px = pixmap.pixel((chip_x + 6.0) as u32, (chip_y + 6.0) as u32).expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], [122, 162, 247]);
    }

    #[test]
    fn text_is_rendered_inside_time_island() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &test_model(), TOKYO_NIGHT, 1.0);
        let (cx, cy, cw, _ch) = (layout.time_pill.0, layout.time_pill.1, layout.time_pill.2, layout.time_pill.3);
        let mut text_px = 0;
        for py in (cy as u32 + 4)..(cy as u32 + 26) {
            for px in (cx as u32 + 10)..(cx as u32 + cw as u32 - 10) {
                if let Some(p) = pixmap.pixel(px, py) {
                    let rgba = [p.red(), p.green(), p.blue()];
                    if rgba != [TOKYO_NIGHT.bg[0], TOKYO_NIGHT.bg[1], TOKYO_NIGHT.bg[2]]
                        && rgba != [TOKYO_NIGHT.hover[0], TOKYO_NIGHT.hover[1], TOKYO_NIGHT.hover[2]]
                        && p.alpha() > 0
                    {
                        text_px += 1;
                    }
                }
            }
        }
        assert!(text_px > 30, "expected text pixels in time island, got {text_px}");
    }

    #[test]
    fn popup_layout_clamps_and_hit_tests() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.brightness = 100.0;

        // Panel is centered under the time island, clamped to [8, width-246].
        let bar_w = 1440.0;
        let layout = layout_bar(bar_w, &mut engine, &model);
        let popup = layout.popup.expect("popup layout");
        let want_x = (layout.time_pill.0 + layout.time_pill.2 / 2.0 - POPUP_W / 2.0)
            .clamp(8.0, bar_w - POPUP_W - 8.0);
        assert_eq!(popup.rect, (want_x, 48.0, 238.0, 108.0));

        // A narrow bar forces the right clamp (cluster stays centered).
        let narrow = layout_bar(400.0, &mut engine, &model);
        let np = narrow.popup.expect("popup");
        let want_x_narrow = (narrow.time_pill.0 + narrow.time_pill.2 / 2.0 - POPUP_W / 2.0)
            .clamp(8.0, 400.0 - POPUP_W - 8.0);
        assert_eq!(np.rect.0, want_x_narrow);
        assert_eq!(np.rect.0, 124.0, "cluster center 243 -> panel left edge at 124");

        // Slider at 100%: handle sits at the right end of the groove.
        assert!(popup.handle_cx > popup.groove.0 + popup.groove.2 * 0.9);

        // Slider value mapping: groove start -> 20, end -> 100, snapped to 5.
        let gx = popup.groove.0;
        let gw = popup.groove.2;
        assert_eq!(popup.slider_value_at(gx), 20.0);
        assert_eq!(popup.slider_value_at(gx + gw), 100.0);
        assert_eq!(popup.slider_value_at(gx + gw * 0.5), 60.0);
        assert_eq!(popup.slider_value_at(gx + gw * 0.13), 30.0, "snaps to step 5");

        // Buttons: 4 rows, centered; hit test inside first and last.
        assert_eq!(popup.buttons.len(), 4);
        let (bx, by, bw, bh) = popup.buttons[0];
        assert_eq!(popup.button_at(bx + bw / 2.0, by + bh / 2.0), Some(0));
        let (lx, ly, lw, lh) = popup.buttons[3];
        assert_eq!(popup.button_at(lx + lw / 2.0, ly + lh / 2.0), Some(3));
        assert_eq!(popup.button_at(bx - 1.0, by + 1.0), None);

        // Popup rect contains all buttons.
        for b in popup.buttons {
            assert!(rect_contains(popup.rect, b.0 + 1.0, b.1 + 1.0));
        }
    }

    #[test]
    fn popup_is_drawn_when_open() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, TOKYO_NIGHT, 1.0);
        let popup = layout.popup.expect("popup");

        // Panel bg present between the two rows at panel center x.
        let mid = ((popup.rect.0 + popup.rect.2 / 2.0) as u32, (popup.rect.1 + 44.0) as u32);
        let px = pixmap.pixel(mid.0, mid.1).expect("pixel");
        assert_eq!(
            [px.red(), px.green(), px.blue()],
            [TOKYO_NIGHT.bg[0], TOKYO_NIGHT.bg[1], TOKYO_NIGHT.bg[2]]
        );
    }

    #[test]
    fn button_hover_ring_is_accent() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.hover_button = Some(0);
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, TOKYO_NIGHT, 1.0);
        let popup = layout.popup.expect("popup");
        // The stroked ring is anti-aliased: count near-accent pixels around
        // the button's circle (radius ~21.5) and require a visible ring.
        let (bx, by, bw, bh) = popup.buttons[0];
        let cx = bx + bw / 2.0;
        let cy = by + bh / 2.0;
        let mut ring_px = 0;
        for py in (by as u32 - 2)..(by as u32 + bh as u32 + 2) {
            for px in (bx as u32 - 2)..(bx as u32 + bw as u32 + 2) {
                let p = pixmap.pixel(px, py).expect("pixel");
                let (r, g, b) = (p.red() as i32, p.green() as i32, p.blue() as i32);
                if (r - 122).abs() < 40 && (g - 162).abs() < 40 && (b - 247).abs() < 40 {
                    let dx = px as f32 + 0.5 - cx;
                    let dy = py as f32 + 0.5 - cy;
                    let dist = dx.hypot(dy);
                    if (18.0..=24.0).contains(&dist) {
                        ring_px += 1;
                    }
                }
            }
        }
        assert!(
            ring_px > 25,
            "expected an accent ring around the hovered button, got {ring_px} px"
        );
    }
}

#[cfg(test)]
mod ring_debug {
    use super::tests::test_model;
    use super::*;

    #[test]
    fn dump_hover_button() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.hover_button = Some(0);
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, TOKYO_NIGHT, 1.0);
        let popup = layout.popup.expect("popup");
        let (bx, by, bw, bh) = popup.buttons[0];
        println!("button rect: {bx},{by} {bw}x{bh}");
        let png = pixmap.encode_png().expect("encode");
        std::fs::write("/tmp/hover-button.png", png).expect("save");
    }
}
