//! Software rendering for the F0 spike bar: tiny-skia canvas + cosmic-text
//! layout, rasterized into an shm-mapped canvas.
//!
//! This module is free of Wayland code so the drawing primitives and the
//! pixel-format conversion can be unit tested without a compositor.

use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping, SwashCache};
use tiny_skia::Pixmap;

/// Bar colors (RGBA, 0-255 per channel).
#[derive(Clone, Copy)]
pub struct Colors {
    pub bg: [u8; 4],
    pub fg: [u8; 4],
}

/// Spike palette: dark slate background, near-white foreground.
pub const SPIKE_COLORS: Colors = Colors {
    bg: [24, 26, 37, 255],
    fg: [225, 229, 244, 255],
};

/// Font metrics for the spike bar (px).
const FONT_SIZE: f32 = 14.0;
const LINE_HEIGHT: f32 = 20.0;

/// Draws the spike bar: opaque background with `label` vertically centered,
/// left-padded by `pad` pixels.
pub fn draw_bar(
    pixmap: &mut Pixmap,
    font_system: &mut FontSystem,
    swash: &mut SwashCache,
    label: &str,
    colors: Colors,
    pad: u32,
) {
    let width = pixmap.width();
    let height = pixmap.height();
    pixmap.fill(tiny_skia::Color::from_rgba8(
        colors.bg[0],
        colors.bg[1],
        colors.bg[2],
        colors.bg[3],
    ));

    let mut buffer = Buffer::new(font_system, Metrics::new(FONT_SIZE, LINE_HEIGHT));
    buffer.set_text(label, &Attrs::new(), Shaping::Basic, None);
    buffer.shape_until_scroll(font_system, false);

    let mut canvas = pixmap.data_mut();
    for run in buffer.layout_runs() {
        // Center the line vertically; line_y is the baseline offset of the run.
        let y_off = (height as f32 - run.line_height) / 2.0;
        for glyph in run.glyphs {
            // physical() expects the offset of the line's top edge; glyph.y is
            // already relative to the line top, not to the baseline.
            let physical = glyph.physical((pad as f32, y_off + run.line_top), 1.0);
            let Some(image) = swash.get_image(font_system, physical.cache_key) else {
                continue;
            };
            // Color (non-mask) glyphs (e.g. emoji) are out of spike scope.
            if image.content != cosmic_text::SwashContent::Mask {
                continue;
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
                    blend_pixel(&mut canvas, (px as u32, py as u32), width, colors, coverage);
                }
            }
        }
    }
}

/// Blends one foreground-alpha pixel over the opaque background, writing
/// premultiplied-safe RGBA into the tiny-skia canvas.
fn blend_pixel(
    canvas: &mut [u8],
    pos: (u32, u32),
    width: u32,
    colors: Colors,
    coverage: u32,
) {
    let idx = ((pos.1 * width + pos.0) * 4) as usize;
    let a = coverage;
    let inv = 255 - a;
    for c in 0..3 {
        canvas[idx + c] = ((colors.fg[c] as u32 * a + colors.bg[c] as u32 * inv) / 255) as u8;
    }
    canvas[idx + 3] = 255;
}

/// Converts a premultiplied RGBA8 tiny-skia canvas into little-endian
/// ARGB8888 byte order (B, G, R, A) for wl_shm buffers.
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
        let src = [1, 2, 3, 4, 200, 100, 50, 255];
        let mut dst = [0u8; 8];
        rgba_to_bgra(&src, &mut dst);
        assert_eq!(dst, [3, 2, 1, 4, 50, 100, 200, 255]);
    }

    #[test]
    fn draw_bar_paints_background_and_text_pixels() {
        let mut font_system = FontSystem::new();
        let mut swash = SwashCache::new();
        let mut pixmap = Pixmap::new(240, 32).expect("pixmap");

        draw_bar(&mut pixmap, &mut font_system, &mut swash, "oh-shell", SPIKE_COLORS, 16);

        let bg = SPIKE_COLORS.bg;
        let first_pixel = [pixmap.data()[0], pixmap.data()[1], pixmap.data()[2], pixmap.data()[3]];
        assert_eq!(first_pixel, bg, "top-left pixel must be the background color");

        let text_pixels = pixmap
            .data()
            .chunks_exact(4)
            .filter(|p| p[0] != bg[0] || p[1] != bg[1] || p[2] != bg[2])
            .count();
        assert!(text_pixels > 20, "expected rendered text pixels, got {text_pixels}");
    }

    #[test]
    fn draw_bar_keeps_alpha_opaque() {
        let mut font_system = FontSystem::new();
        let mut swash = SwashCache::new();
        let mut pixmap = Pixmap::new(100, 24).expect("pixmap");
        draw_bar(&mut pixmap, &mut font_system, &mut swash, "test", SPIKE_COLORS, 8);
        assert!(pixmap.data().chunks_exact(4).all(|p| p[3] == 255));
    }
}
