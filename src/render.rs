//! Software rendering for the spike bar: tiny-skia canvas + cosmic-text
//! layout, rasterized into an shm-mapped canvas.
//!
//! Visual target: the user's running quickshell config — a transparent top
//! bar with a centered island cluster (workspaces | focused app | hora·fecha)
//! in Tokyo Night colors. Text is rasterized through FreeType with light
//! hinting (crate::raster) — the Qt/GTK methodology — with a swash fallback.
//! This module is free of Wayland code so drawing
//! primitives and pixel conversion can be unit tested without a compositor.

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
    bg: [26, 27, 38, 255],     // #1a1b26
    fg: [192, 202, 245, 255],  // #c0caf5
    accent: [122, 162, 247, 255], // #7aa2f7
    hover: [47, 51, 77, 255],  // #2f334d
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
}

pub struct WsChip {
    pub label: String,
    pub focused: bool,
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
                        let coverage =
                            image.data[(row * place.width + col) as usize] as u32;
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
    let paint = Paint {
        shader: tiny_skia::Shader::SolidColor(Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(&path, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::identity(), None);
}

/// One island pill: bg fill + 1px border in the hover color (quickshell look).
fn draw_pill(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, colors: Colors, radius: f32) {
    fill_rounded(pixmap, x, y, w, h, radius, colors.hover);
    fill_rounded(pixmap, x + 1.0, y + 1.0, w - 2.0, h - 2.0, radius - 1.0, colors.bg);
}

/// Renders the full frame: transparent canvas, centered island cluster.
/// `scale` is the buffer scale (buffer px = logical px * scale); all quickshell
/// geometry is defined in logical pixels and multiplied here. Returns the
/// cluster's bounding box `(x, y, w, h)` in buffer pixels.
pub fn draw_bar(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    colors: Colors,
    scale: f32,
) -> (f32, f32, f32, f32) {
    let s = scale;
    let bar_w = pixmap.width() as f32;
    let time_text = format!("{}  ·  {}", model.time_text, model.date_text);

    let island_y = ISLAND_Y * s;
    let island_h = ISLAND_H * s;
    let island_spacing = ISLAND_SPACING * s;
    let pill_radius = PILL_RADIUS * s;
    let ws_pill_pad = WS_PILL_PAD * s;
    let text_pill_pad = TEXT_PILL_PAD * s;
    let chip_w = CHIP_W * s;
    let chip_h = CHIP_H * s;
    let chip_radius = CHIP_RADIUS * s;
    let chip_gap = CHIP_GAP * s;

    let ws_row_w = model.workspaces.len() as f32 * chip_w
        + model.workspaces.len().saturating_sub(1) as f32 * chip_gap;
    let ws_pill_w = ws_row_w + ws_pill_pad * 2.0;
    let app_w = if model.focused_app.is_empty() {
        0.0
    } else {
        engine.measure(&model.focused_app, s) + text_pill_pad * 2.0
    };
    let time_w = engine.measure(&time_text, s) + text_pill_pad * 2.0;

    let island_count = 1.0 + f32::from(!model.focused_app.is_empty()) + 1.0;
    let total = ws_pill_w + app_w + time_w + island_spacing * (island_count - 1.0);
    let mut x = ((bar_w - total) / 2.0).max(0.0);

    // --- workspaces island ---
    draw_pill(pixmap, x, island_y, ws_pill_w, island_h, colors, pill_radius);
    let mut chip_x = x + ws_pill_pad;
    let chip_y = island_y + (island_h - chip_h) / 2.0;
    for chip in &model.workspaces {
        if chip.focused {
            fill_rounded(pixmap, chip_x, chip_y, chip_w, chip_h, chip_radius, colors.accent);
        }
        let label_w = engine.measure(&chip.label, s);
        let tx = chip_x + (chip_w - label_w) / 2.0;
        let ty = chip_y + (chip_h - TEXT_LINE * s) / 2.0;
        let color = if chip.focused { colors.bg } else { colors.fg };
        engine.draw_text(pixmap, &chip.label, tx, ty, s, color);
        chip_x += chip_w + chip_gap;
    }
    x += ws_pill_w + island_spacing;

    // --- focused app island (hidden when no window is focused) ---
    if !model.focused_app.is_empty() {
        draw_pill(pixmap, x, island_y, app_w, island_h, colors, pill_radius);
        engine.draw_text(
            pixmap,
            &model.focused_app,
            x + text_pill_pad,
            island_y + (island_h - TEXT_LINE * s) / 2.0,
            s,
            colors.fg,
        );
        x += app_w + island_spacing;
    }

    // --- hora · fecha island ---
    draw_pill(pixmap, x, island_y, time_w, island_h, colors, pill_radius);
    engine.draw_text(
        pixmap,
        &time_text,
        x + text_pill_pad,
        island_y + (island_h - TEXT_LINE * s) / 2.0,
        s,
        colors.fg,
    );
    let cluster_x = ((bar_w - total) / 2.0).max(0.0);
    (cluster_x, island_y, total, island_h)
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
        let model = BarModel {
            workspaces: vec![
                WsChip { label: "1".into(), focused: true },
                WsChip { label: "2".into(), focused: false },
            ],
            focused_app: String::new(),
            time_text: "10:30".into(),
            date_text: "lun 25 dic".into(),
        };
        let (cx, cy, cw, ch) = draw_bar(&mut pixmap, &mut engine, &model, TOKYO_NIGHT, 1.0);

        // Cluster bounds sane and centered.
        assert_eq!((cy, ch), (5.0, 30.0));
        let centered_left = cx;
        let centered_right = 400.0 - (cx + cw);
        assert!((centered_left - centered_right).abs() < 2.0, "not centered: {cx} {cw}");

        // Pill background present inside the time island.
        let inside = pixmap.pixel((cx + cw - 10.0) as u32, (cy + 15.0) as u32).expect("pixel");
        assert_eq!([inside.red(), inside.green(), inside.blue(), inside.alpha()], TOKYO_NIGHT.bg);

        // Far-left canvas stays fully transparent (no bar background fill).
        let corner = pixmap.pixel(2, 2).expect("pixel");
        assert_eq!(corner.alpha(), 0, "bar background must be transparent");
    }

    #[test]
    fn draw_bar_draws_focused_chip_with_accent() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let model = BarModel {
            workspaces: vec![WsChip { label: "1".into(), focused: true }],
            focused_app: String::new(),
            time_text: "10:30".into(),
            date_text: "lun 25 dic".into(),
        };
        let (cx, cy, _cw, _ch) = draw_bar(&mut pixmap, &mut engine, &model, TOKYO_NIGHT, 1.0);

        // Solid accent inside the chip, clear of the rounded corners and of
        // the centered glyph (which hinted rendering may cover).
        let chip_x = cx + WS_PILL_PAD;
        let chip_y = cy + (ISLAND_H - CHIP_H) / 2.0;
        let px = pixmap.pixel((chip_x + 6.0) as u32, (chip_y + 6.0) as u32).expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], [122, 162, 247]);
    }

    #[test]
    fn text_is_rendered_inside_time_island() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let model = BarModel {
            workspaces: vec![],
            focused_app: String::new(),
            time_text: "10:30".into(),
            date_text: "lun 25 dic".into(),
        };
        let (cx, cy, cw, _ch) = draw_bar(&mut pixmap, &mut engine, &model, TOKYO_NIGHT, 1.0);
        // Pixels inside the island that are neither bg nor border => text.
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
}

#[cfg(test)]
mod hinted_raster_tests {
    use super::*;

    /// The whole point of the FreeType path: light hinting snaps vertical
    /// stems, so the tallest column of a stem glyph must be near-solid
    /// coverage. Unhinted outlines (swash) spread the same stem over two
    /// columns of ~50% gray.
    #[test]
    fn hinted_stem_is_solid() {
        let mut fs = FontSystem::new();
        let attrs = Attrs::new().family(cosmic_text::Family::Name(TEXT_FAMILY));
        let mut buffer = Buffer::new(&mut fs, Metrics::new(TEXT_SIZE, TEXT_LINE));
        buffer.set_text("l", &attrs, Shaping::Basic, None);
        buffer.shape_until_scroll(&mut fs, false);
        let glyph = buffer.layout_runs().next().expect("run").glyphs[0].clone();

        let mut raster = HintedRaster::new().expect("freetype init");
        let info = fs.db().face(glyph.font_id).expect("face");
        let path = match &info.source {
            cosmic_text::fontdb::Source::File(p) => p.clone(),
            cosmic_text::fontdb::Source::SharedFile(p, _) => p.clone(),
            _ => panic!("system Noto Sans should be a file-backed font"),
        };
        let g = raster
            .glyph(&path, info.index, glyph.glyph_id, TEXT_SIZE as u32)
            .expect("hinted glyph");

        let max_column = (0..g.width)
            .map(|c| (0..g.height).map(|r| g.coverage[r * g.width + c] as u32).sum::<u32>())
            .max()
            .expect("columns");
        // 12px 'l': stem ~9-11px tall; a snapped column is ~90%+ solid.
        println!("'l' bitmap {}x{}, max column coverage sum = {max_column}", g.width, g.height);
        assert!(max_column > 8 * 220, "stem column not solid enough: {max_column}");
    }

    #[test]
    fn hinted_text_renders_in_bar() {
        let mut engine = TextEngine::new();
        assert!(engine.raster.is_some(), "FreeType must initialize");
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let model = BarModel {
            workspaces: vec![WsChip { label: "1".into(), focused: true }],
            focused_app: String::new(),
            time_text: "10:30".into(),
            date_text: "lun 25 dic".into(),
        };
        let (cx, cy, cw, _ch) = draw_bar(&mut pixmap, &mut engine, &model, TOKYO_NIGHT, 1.0);
        let mut bright = 0;
        for py in (cy as u32 + 4)..(cy as u32 + 26) {
            for px in (cx as u32 + 10)..(cx as u32 + cw as u32 - 10) {
                if let Some(p) = pixmap.pixel(px, py) {
                    let rgba = [p.red(), p.green(), p.blue()];
                    if rgba != [TOKYO_NIGHT.bg[0], TOKYO_NIGHT.bg[1], TOKYO_NIGHT.bg[2]]
                        && rgba != [TOKYO_NIGHT.hover[0], TOKYO_NIGHT.hover[1], TOKYO_NIGHT.hover[2]]
                        && p.alpha() > 0
                    {
                        bright += 1;
                    }
                }
            }
        }
        assert!(bright > 30, "expected text pixels, got {bright}");
    }
}
