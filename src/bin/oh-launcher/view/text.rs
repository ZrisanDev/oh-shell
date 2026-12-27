//! Text shaping and rasterization for the launcher view (F12 T3).
//!
//! The bar's methodology, reused in miniature: cosmic-text shapes and
//! positions, FreeType renders each glyph with light hinting (the bar's
//! `src/raster.rs`, included verbatim through `#[path]`), and swash is the
//! fallback for fonts FreeType cannot load from a file. Kept separate from
//! the bar's render module so the launcher never links bar code directly.

#[path = "../../../raster.rs"]
mod raster;

use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping, SwashCache};
use tiny_skia::Pixmap;

/// Straight-alpha RGBA color.
pub type Rgba = [u8; 4];

/// One text style: size, line height, and family (all logical pixels).
#[derive(Clone, Copy, Debug)]
pub struct TextSpec<'a> {
    pub size: f32,
    pub line_height: f32,
    pub family: &'a str,
}

/// Shared text machinery, one per launcher process. Not `Sync`: all
/// rasterization happens on the event-loop thread.
pub struct TextEngine {
    font_system: FontSystem,
    swash: SwashCache,
    db: cosmic_text::fontdb::Database,
    raster: Option<raster::HintedRaster>,
}

impl TextEngine {
    pub fn new() -> TextEngine {
        let font_system = FontSystem::new();
        let db = font_system.db().clone();
        let raster = raster::HintedRaster::new().ok();
        Self {
            font_system,
            swash: SwashCache::new(),
            db,
            raster,
        }
    }

    /// Shapes `text` at `spec` scaled by `scale` (device pixels).
    fn shape(&mut self, text: &str, spec: TextSpec<'_>, scale: f32) -> Buffer {
        let attrs = Attrs::new().family(cosmic_text::Family::Name(spec.family));
        let mut buffer = Buffer::new(
            &mut self.font_system,
            Metrics::new(spec.size * scale, spec.line_height * scale),
        );
        buffer.set_text(text, &attrs, Shaping::Basic, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
    }

    /// Width of the first shaped line in device pixels.
    pub fn width(&mut self, text: &str, spec: TextSpec<'_>, scale: f32) -> f32 {
        self.shape(text, spec, scale)
            .layout_runs()
            .next()
            .map_or(0.0, |run| run.line_w)
    }

    /// X offset of the caret before byte `index` of `text` (device pixels).
    /// `index` is expected to be a char boundary (the view clamps that).
    pub fn caret_x(&mut self, text: &str, index: usize, spec: TextSpec<'_>, scale: f32) -> f32 {
        let end = index.min(text.len());
        self.width(&text[..end], spec, scale)
    }

    /// Fits `text` into `max_w` device pixels by truncating at a char edge
    /// and appending `…`; never splits a grapheme, trailing spaces before the
    /// ellipsis are trimmed. Returns the elided text and its width; text that
    /// already fits comes back untouched.
    pub fn elide(
        &mut self,
        text: &str,
        max_w: f32,
        spec: TextSpec<'_>,
        scale: f32,
    ) -> (String, f32) {
        let full = self.width(text, spec, scale);
        if full <= max_w {
            return (text.to_string(), full);
        }
        let chars: Vec<char> = text.chars().collect();
        // Largest `lo` with width(chars[..lo] + "…") <= max_w.
        let mut lo = 0;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let mut candidate: String = chars[..mid].iter().collect();
            candidate.push('…');
            if self.width(&candidate, spec, scale) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let kept: String = chars[..lo]
            .iter()
            .collect::<String>()
            .trim_end()
            .to_string();
        if kept.is_empty() {
            return (String::new(), 0.0);
        }
        let mut out = kept;
        out.push('…');
        let width = self.width(&out, spec, scale);
        (out, width)
    }

    /// Draws `text` with its line box top-left at device-pixel (`x`, `y`),
    /// alpha-blended over the canvas. FreeType hinted when the font lives in
    /// a readable file, swash otherwise.
    pub fn draw(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        spec: TextSpec<'_>,
        scale: f32,
        color: Rgba,
    ) {
        let buffer = self.shape(text, spec, scale);
        let width = pixmap.width();
        let height = pixmap.height();
        let mut canvas = pixmap.data_mut();
        let pixel_size = (spec.size * scale).round() as u32;
        for run in buffer.layout_runs() {
            // Hinted rendering snaps to integer positions: round the baseline
            // once per run, like GTK/Qt do.
            let baseline = (y + run.line_y).round() as i32;
            for glyph in run.glyphs {
                let px = glyph.physical((x, 0.0), 1.0).x;

                if let (Some(raster), Some(info)) =
                    (self.raster.as_mut(), self.db.face(glyph.font_id))
                {
                    let source = match &info.source {
                        cosmic_text::fontdb::Source::File(path) => Some(path),
                        cosmic_text::fontdb::Source::SharedFile(path, _) => Some(path),
                        cosmic_text::fontdb::Source::Binary(_) => None,
                    };
                    if let Some(path) = source {
                        if let Some(g) = raster.glyph(path, info.index, glyph.glyph_id, pixel_size)
                        {
                            let ox = px + g.left;
                            let oy = baseline - g.top;
                            for row in 0..g.height {
                                let py = oy + row as i32;
                                if py < 0 || py >= height as i32 {
                                    continue;
                                }
                                for col in 0..g.width {
                                    let cx = ox + col as i32;
                                    if cx < 0 || cx >= width as i32 {
                                        continue;
                                    }
                                    let coverage = g.coverage[row * g.width + col];
                                    if coverage == 0 {
                                        continue;
                                    }
                                    blend_pixel(
                                        &mut canvas,
                                        width,
                                        (cx as u32, py as u32),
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
                let physical = glyph.physical((x, y + run.line_top), 1.0);
                let Some(image) = self
                    .swash
                    .get_image(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };
                if image.content != cosmic_text::SwashContent::Mask {
                    continue; // color glyphs out of scope
                }
                let place = &image.placement;
                for row in 0..place.height {
                    let py = physical.y + place.top as i32 + row as i32;
                    if py < 0 || py >= height as i32 {
                        continue;
                    }
                    for col in 0..place.width {
                        let cx = physical.x + place.left as i32 + col as i32;
                        if cx < 0 || cx >= width as i32 {
                            continue;
                        }
                        let coverage = image.data[(row * place.width + col) as usize];
                        if coverage == 0 {
                            continue;
                        }
                        blend_pixel(&mut canvas, width, (cx as u32, py as u32), color, coverage);
                    }
                }
            }
        }
    }
}

/// Blends one opaque-color pixel with glyph `coverage` (0-255) over the
/// canvas, premultiplied-alpha correct.
fn blend_pixel(canvas: &mut [u8], width: u32, pos: (u32, u32), color: Rgba, coverage: u8) {
    let idx = ((pos.1 * width + pos.0) * 4) as usize;
    let a = (coverage as u16 * color[3] as u16 + 127) / 255;
    let inv = 255 - a;
    for c in 0..3 {
        canvas[idx + c] = ((color[c] as u16 * a + canvas[idx + c] as u16 * inv) / 255) as u8;
    }
    canvas[idx + 3] = ((a + canvas[idx + 3] as u16 * inv / 255).min(255)) as u8;
}
