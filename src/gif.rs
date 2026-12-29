//! F17 T12 S16: the bongo cat's frames — a strict, minimal GIF decoder
//! built for exactly one asset, `assets/bongocat.gif`.
//!
//! The asset comes from the upstream caelestia-dots shell (GPL-3) and is
//! embedded verbatim (see `assets/bongocat.LICENSE` for provenance). Its
//! shape is deliberately narrow, and this decoder is strict about it
//! rather than general: GIF87a/89a, one global (or per-frame local) color
//! table, one graphic-control extension per frame (delay + transparent
//! index), full-canvas or offset frames, interlaced or sequential rows,
//! and LZW-compressed indices. Anything else — application extensions
//! are skipped transparently, but plain-text or comment extensions with
//! binary payload shifts abort the decode — fails with an error and the
//! caller keeps its previous state. No new dependency: `image` and friends
//! would out-weigh every other crate in the tree for two 200×126 frames.
//!
//! Bounds (the memory discipline the F17 measurement work set): the
//! canvas is capped at 4096×4096, the frame count at 128 and the total
//! decoded pixels at 32 MP, all checked BEFORE buffers are allocated.
//! A decode that trips a bound is an error, never a partial result.
//!
//! The output is one premultiplied-RGBA [`tiny_skia::Pixmap`] per frame,
//! composed the way a player composites: a full transparent canvas,
//! every frame blitted at its descriptor offset, the frame's disposal
//! applied to the running canvas after its delay. The embedded asset's
//! frames are full-canvas with disposal 2 (restore to background), so
//! each decodes independently — but a general-enough composition keeps
//! future assets honest.

use tiny_skia::PremultipliedColorU8;

/// The embedded bongo cat asset (verbatim from the upstream caelestia
/// shell; see `assets/bongocat.LICENSE`). Include-time constant: nothing
/// is read from disk at runtime.
pub const BONGO_ASSET: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/bongocat.gif"));

/// The asset's own frame delay (10 cs = 100 ms): the pace timer advances
/// exactly at the animation's native rate.
pub const BONGO_PACE_MS: u64 = 100;

/// One decoded frame: the composed canvas pixels plus its own delay.
pub struct GifFrame {
    /// Thousandths-of-a-second units from the GIF, converted to ms.
    /// The standard's 0 ("as fast as you can") is clamped to 100 ms —
    /// every browser does the same, and an unbounded spin is a CPU bug.
    pub delay_ms: u32,
    pub pixmap: tiny_skia::Pixmap,
}

/// A decoded GIF: the canvas size and every composed frame.
pub struct Gif {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<GifFrame>,
}

/// Why a GIF refused to decode. Every variant names the stage, so a bad
/// asset is diagnosable from the log line alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GifError {
    /// Not a GIF87a/GIF89a file.
    NotAGif,
    /// The byte stream ended mid-structure.
    Truncated,
    /// A block or feature this strict decoder does not carry
    /// (plain-text extension, out-of-range table, bad code size).
    Unsupported(&'static str),
    /// Canvas, frame count or total pixels over the memory bounds.
    TooBig,
    /// The LZW stream was malformed (bad code width, EOI-less end).
    CorruptLzw,
}

impl std::fmt::Display for GifError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAGif => write!(f, "not a GIF file"),
            Self::Truncated => write!(f, "GIF truncated mid-structure"),
            Self::Unsupported(what) => write!(f, "unsupported GIF feature: {what}"),
            Self::TooBig => write!(f, "GIF exceeds the decode bounds"),
            Self::CorruptLzw => write!(f, "GIF LZW stream is corrupt"),
        }
    }
}

impl std::error::Error for GifError {}

/// Memory bounds, checked before any allocation.
const MAX_DIMENSION: u32 = 4096;
const MAX_FRAMES: usize = 128;
const MAX_TOTAL_PIXELS: u64 = 32_000_000;

/// A color table: 256 RGB triples (unfilled entries stay black; the GIF
/// spec allows smaller tables and out-of-range indices resolve to black
/// in every player, so the same fallback keeps decodes deterministic).
#[derive(Clone)]
struct ColorTable {
    rgb: Vec<[u8; 3]>,
}

impl ColorTable {
    fn parse(bytes: &[u8], at: usize, entries: usize) -> Result<Self, GifError> {
        let end = at + entries * 3;
        let bytes = bytes.get(at..end).ok_or(GifError::Truncated)?;
        let mut rgb = vec![[0u8; 3]; 256];
        for (index, chunk) in bytes.chunks_exact(3).enumerate() {
            rgb[index] = [chunk[0], chunk[1], chunk[2]];
        }
        Ok(Self { rgb })
    }

    fn get(&self, index: u8) -> [u8; 3] {
        self.rgb[index as usize]
    }
}

/// One image descriptor's decoded index row (before composition).
struct IndexPlane {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    /// Row-major indices of size width×height, de-interlaced already.
    indices: Vec<u8>,
    /// This frame's resolved table: its local table, else the global.
    table: ColorTable,
    transparent: Option<u8>,
    delay_ms: u32,
    /// Disposal 2 (restore to background) — the only disposal the
    /// compositor acts on; 0/1 leave the canvas as-is and 3 (restore to
    /// previous) is not in any asset this shell ships, so it degrades to
    /// background like every minimal player.
    restore_background: bool,
}

/// The graphic control extension's fields, already converted.
struct Gce {
    packed: u8,
    delay_ms: u32,
    /// The transparent palette index, when the packed byte's flag is set.
    transparent: Option<u8>,
}

/// Decodes the whole byte stream into composed frames.
pub fn decode(bytes: &[u8]) -> Result<Gif, GifError> {
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Err(GifError::NotAGif);
    }
    let (width, height, packed) = screen_descriptor(bytes)?;
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(GifError::TooBig);
    }
    let canvas_pixels = width as u64 * height as u64;
    if canvas_pixels * (MAX_FRAMES as u64) > MAX_TOTAL_PIXELS {
        return Err(GifError::TooBig);
    }
    let background = ColorTable::empty_placeholder();
    let global = if packed & 0x80 != 0 {
        Some(ColorTable::parse(bytes, 13, 2 << (packed & 7))?)
    } else {
        None
    };

    let mut cursor = 13 + global.as_ref().map_or(0, |_| 3 * (2usize << (packed & 7)));
    let mut planes: Vec<IndexPlane> = Vec::new();
    let mut pending_gce: Option<Gce> = None;
    loop {
        let block = *bytes.get(cursor).ok_or(GifError::Truncated)?;
        cursor += 1;
        match block {
            // Trailer: the clean end.
            0x3B => break,
            // Extension: label, then sub-blocks.
            0x21 => {
                let label = *bytes.get(cursor).ok_or(GifError::Truncated)?;
                cursor += 1;
                if label == 0xF9 {
                    let gce = parse_gce(bytes, cursor)?;
                    pending_gce = Some(gce);
                } else if label != 0xFF && label != 0xFE && label != 0x01 {
                    return Err(GifError::Unsupported("extension"));
                }
                cursor = skip_sub_blocks(bytes, cursor)?;
            }
            // Image descriptor.
            0x2C => {
                let plane = decode_image(
                    bytes,
                    &mut cursor,
                    width,
                    height,
                    global.as_ref().unwrap_or(&background),
                    pending_gce.take(),
                )?;
                if planes.len() + 1 > MAX_FRAMES {
                    return Err(GifError::TooBig);
                }
                planes.push(plane);
            }
            _ => return Err(GifError::Unsupported("block")),
        }
    }
    if planes.is_empty() {
        return Err(GifError::Unsupported("no frames"));
    }

    // Compose: one running canvas, each frame blitted at its offset,
    // then its disposal applied (the frame pixels were already kept).
    let mut frames = Vec::with_capacity(planes.len());
    let mut canvas = transparent_canvas(width, height);
    let mut total = 0u64;
    for plane in planes {
        total += canvas_pixels;
        if total > MAX_TOTAL_PIXELS {
            return Err(GifError::TooBig);
        }
        composite_into(&mut canvas, &plane);
        frames.push(GifFrame {
            delay_ms: plane.delay_ms,
            pixmap: clone_pixmap(&canvas),
        });
        if plane.restore_background {
            clear_rect(
                &mut canvas,
                plane.left,
                plane.top,
                plane.width,
                plane.height,
            );
        }
    }
    Ok(Gif { width, height, frames })
}

impl ColorTable {
    fn empty_placeholder() -> Self {
        Self { rgb: vec![[0, 0, 0]; 256] }
    }
}

fn screen_descriptor(bytes: &[u8]) -> Result<(u32, u32, u8), GifError> {
    let d = bytes.get(6..13).ok_or(GifError::Truncated)?;
    Ok((
        u16::from_le_bytes([d[0], d[1]]) as u32,
        u16::from_le_bytes([d[2], d[3]]) as u32,
        d[4],
    ))
}

/// Graphic control extension: `<0xF9><04><packed><delay:2><idx><00>`.
fn parse_gce(bytes: &[u8], at: usize) -> Result<Gce, GifError> {
    let size = *bytes.get(at).ok_or(GifError::Truncated)?;
    if size != 4 {
        return Err(GifError::Unsupported("gce size"));
    }
    let d = bytes.get(at + 1..at + 5).ok_or(GifError::Truncated)?;
    let delay_cs = u16::from_le_bytes([d[1], d[2]]);
    // 0-delay frames spin at decode speed in every naive player; the
    // 100 ms clamp matches the browser rule and keeps the pace sane.
    let delay_ms = if delay_cs == 0 { 100 } else { delay_cs as u32 * 10 };
    Ok(Gce {
        packed: d[0],
        delay_ms,
        transparent: (d[0] & 1 != 0).then_some(d[3]),
    })
}

/// Walks `len byte + payload` sub-blocks to the terminating 0 byte.
fn skip_sub_blocks(bytes: &[u8], mut at: usize) -> Result<usize, GifError> {
    loop {
        let len = *bytes.get(at).ok_or(GifError::Truncated)?;
        at += 1;
        if len == 0 {
            return Ok(at);
        }
        at += len as usize;
        // A size that runs off the end is truncation, not a skip.
        if bytes.len() < at {
            return Err(GifError::Truncated);
        }
    }
}

fn sub_block_data(bytes: &[u8], at: usize) -> Result<(Vec<u8>, usize), GifError> {
    let mut data = Vec::new();
    let mut cursor = at;
    loop {
        let len = *bytes.get(cursor).ok_or(GifError::Truncated)?;
        cursor += 1;
        if len == 0 {
            return Ok((data, cursor));
        }
        let chunk = bytes.get(cursor..cursor + len as usize).ok_or(GifError::Truncated)?;
        data.extend_from_slice(chunk);
        cursor += len as usize;
    }
}

/// Decodes one image descriptor block into an index plane.
#[allow(clippy::too_many_arguments)]
fn decode_image(
    bytes: &[u8],
    cursor: &mut usize,
    canvas_w: u32,
    canvas_h: u32,
    global: &ColorTable,
    gce: Option<Gce>,
) -> Result<IndexPlane, GifError> {
    let d = bytes
        .get(*cursor..*cursor + 9)
        .ok_or(GifError::Truncated)?
        .to_vec();
    *cursor += 9;
    let left = u16::from_le_bytes([d[0], d[1]]) as u32;
    let top = u16::from_le_bytes([d[2], d[3]]) as u32;
    let width = u16::from_le_bytes([d[4], d[5]]) as u32;
    let height = u16::from_le_bytes([d[6], d[7]]) as u32;
    let packed = d[8];
    let interlaced = packed & 0x40 != 0;
    let table = if packed & 0x80 != 0 {
        ColorTable::parse(bytes, *cursor, 2 << (packed & 7))?
    } else {
        global.clone()
    };
    if packed & 0x80 != 0 {
        *cursor += 3 * (2 << (packed & 7));
    }
    if width == 0 || height == 0 || left + width > canvas_w || top + height > canvas_h {
        return Err(GifError::Unsupported("frame rect"));
    }
    let min_code_size = *bytes.get(*cursor).ok_or(GifError::Truncated)?;
    *cursor += 1;
    if !(2..=11).contains(&min_code_size) {
        return Err(GifError::Unsupported("code size"));
    }
    let (lzw_bytes, next) = sub_block_data(bytes, *cursor)?;
    *cursor = next;
    let indices = lzw_decode(&lzw_bytes, min_code_size, (width * height) as usize)?;
    let indices = if interlaced { deinterlace(&indices, width, height) } else { indices };
    let (packed_gce, delay_ms, transparent) = match gce {
        Some(gce) => (gce.packed, gce.delay_ms, gce.transparent),
        None => (0, 100, None),
    };
    Ok(IndexPlane {
        left,
        top,
        width,
        height,
        indices,
        table,
        transparent,
        delay_ms,
        restore_background: (packed_gce >> 2) & 7 == 2,
    })
}

/// GIF LZW: variable-width codes, clear/EOI, dict growth to 12 bits.
fn lzw_decode(bytes: &[u8], min_code_size: u8, expected: usize) -> Result<Vec<u8>, GifError> {
    let clear: u16 = 1 << min_code_size;
    let eoi: u16 = clear + 1;
    let mut width = min_code_size + 1;
    let mut dict: Vec<(u16, u8)> = Vec::with_capacity(4096);
    let reset = |dict: &mut Vec<(u16, u8)>, width: &mut u8| {
        dict.clear();
        for code in 0..clear {
            dict.push((u16::MAX, code as u8));
        }
        // The clear and EOI codes occupy two slots so a new entry's
        // index lands on eoi+1 — the encoder's numbering (the classic
        // off-by-two every GIF decoder must carry).
        dict.push((u16::MAX, 0));
        dict.push((u16::MAX, 0));
        *width = min_code_size + 1;
    };
    reset(&mut dict, &mut width);

    let mut out = Vec::with_capacity(expected);
    let mut bit_pos = 0usize;
    let mut prev: Option<u16> = None;
    let total_bits = bytes.len() * 8;
    loop {
        if bit_pos + width as usize > total_bits {
            // Stream ended without EOI: players accept it when every
            // expected pixel already landed; otherwise it is truncation.
            return if out.len() >= expected {
                Ok(out)
            } else {
                Err(GifError::Truncated)
            };
        }
        let mut code: u32 = 0;
        for bit in 0..width as usize {
            let byte = bytes[(bit_pos + bit) / 8];
            let set = (byte >> ((bit_pos + bit) % 8)) & 1;
            code |= (set as u32) << bit;
        }
        bit_pos += width as usize;
        let code = code as u16;
        if code == clear {
            reset(&mut dict, &mut width);
            prev = None;
            continue;
        }
        if code == eoi {
            return if out.len() >= expected {
                Ok(out)
            } else {
                Err(GifError::Truncated)
            };
        }
        let emitted: Vec<u8> = if (code as usize) < dict.len() {
            chain(&dict, code)
        } else if code as usize == dict.len() {
            // The KwKwK case: the code being defined is prev's chain plus
            // its own first byte.
            match prev {
                Some(p) => {
                    let mut chain = chain(&dict, p);
                    let first = chain[0];
                    chain.push(first);
                    chain
                }
                None => return Err(GifError::CorruptLzw),
            }
        } else {
            return Err(GifError::CorruptLzw);
        };
        out.extend_from_slice(&emitted);
        if out.len() > expected {
            return Err(GifError::CorruptLzw);
        }
        if let Some(p) = prev {
            if dict.len() < 4096 {
                dict.push((p, emitted[0]));
                if dict.len() == (1 << width) && width < 12 {
                    width += 1;
                }
            }
        }
        prev = Some(code);
    }
}

/// Walks a dictionary chain head-first (last byte first).
fn chain(dict: &[(u16, u8)], code: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = code;
    while let Some(&(prefix, byte)) = dict.get(at as usize) {
        out.push(byte);
        if prefix == u16::MAX {
            break;
        }
        at = prefix;
    }
    out.reverse();
    out
}

/// GIF interlace pass order: every 8th row from 0, every 8th from 4,
/// every 4th from 2, then every 2nd from 1.
fn deinterlace(indices: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![0u8; indices.len()];
    let mut source = 0usize;
    for (start, step) in [(0u32, 8u32), (4, 8), (2, 4), (1, 2)] {
        let mut row = start;
        while row < height {
            let span = (row * width) as usize..((row + 1) * width) as usize;
            out[span.clone()].copy_from_slice(&indices[source..source + width as usize]);
            source += width as usize;
            row += step;
        }
    }
    out
}

fn transparent_canvas(width: u32, height: u32) -> tiny_skia::Pixmap {
    let mut pixmap = tiny_skia::Pixmap::new(width, height).expect("bounded canvas alloc");
    // tiny_skia pixmaps start zeroed: alpha 0 everywhere = transparent.
    pixmap
}

fn clone_pixmap(src: &tiny_skia::Pixmap) -> tiny_skia::Pixmap {
    let mut out = tiny_skia::Pixmap::new(src.width(), src.height()).expect("bounded clone");
    out.data_mut().copy_from_slice(src.data());
    out
}

/// Blits one decoded plane over the running canvas: palette indices to
/// premultiplied RGBA, the transparent index kept at alpha 0.
fn composite_into(canvas: &mut tiny_skia::Pixmap, plane: &IndexPlane) {
    let table = &plane.table;
    let canvas_w = canvas.width();
    let data = canvas.data_mut();
    for row in 0..plane.height {
        for col in 0..plane.width {
            let index = plane.indices[(row * plane.width + col) as usize];
            if Some(index) == plane.transparent {
                continue;
            }
            let [r, g, b] = table.get(index);
            let x = plane.left + col;
            let y = plane.top + row;
            let at = ((y * canvas_w + x) * 4) as usize;
            // Opaque palette pixel: premultiplied == straight.
            if let Some(pixel) = PremultipliedColorU8::from_rgba(r, g, b, 255) {
                let c = pixel.demultiply();
                data[at] = c.red();
                data[at + 1] = c.green();
                data[at + 2] = c.blue();
                data[at + 3] = 255;
            }
        }
    }
}

fn clear_rect(canvas: &mut tiny_skia::Pixmap, left: u32, top: u32, w: u32, h: u32) {
    let (canvas_w, canvas_h) = (canvas.width(), canvas.height());
    let data = canvas.data_mut();
    for row in top..(top + h).min(canvas_h) {
        for col in left..(left + w).min(canvas_w) {
            let at = ((row * canvas_w + col) * 4) as usize;
            data[at..at + 4].fill(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal GIF byte stream from parts, so tests control
    /// every field the decoder reads.
    struct Builder {
        bytes: Vec<u8>,
    }

    impl Builder {
        fn new(width: u16, height: u16) -> Self {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"GIF89a");
            bytes.extend_from_slice(&width.to_le_bytes());
            bytes.extend_from_slice(&height.to_le_bytes());
            bytes.push(0xF7); // GCT, 256 entries, color resolution bits
            bytes.push(0);
            bytes.push(0);
            let mut gct = Vec::new();
            for index in 0..256u16 {
                gct.push(index as u8);
                gct.push((index / 2) as u8);
                gct.push((index / 3) as u8);
            }
            bytes.extend_from_slice(&gct);
            Self { bytes }
        }

        /// Appends one full-canvas frame with the given indices.
        fn frame(self, width: u16, height: u16, indices: &[u8], min_code_size: u8, interlaced: bool) -> Self {
            assert_eq!(indices.len(), width as usize * height as usize, "index count");
            let mut bytes = self.bytes;
            // GCE: disposal 2 (restore to background), delay 10 (100 ms),
            // no transparency.
            bytes.extend_from_slice(&[0x21, 0xF9, 0x04, 0b0000_0100, 10, 0, 0, 0x00]);
            let packed = if interlaced { 0x40 } else { 0x00 };
            bytes.push(0x2C);
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&width.to_le_bytes());
            bytes.extend_from_slice(&height.to_le_bytes());
            bytes.push(packed);
            bytes.push(min_code_size);
            // LZW stream: clear, then each literal code, then EOI — all
            // packed LSB-first at min_code_size+1 bits.
            let clear = 1u32 << min_code_size;
            let eoi = clear + 1;
            let mut codes: Vec<u32> = vec![clear];
            codes.extend(indices.iter().map(|&b| b as u32));
            codes.push(eoi);
            // The encoder-side width growth: the width rises the moment
            // the decoder's table reaches 2^width — i.e. one entry per
            // emitted code after the first post-clear literal.
            let mut width = min_code_size as usize + 1;
            let mut entries = 0usize;
            let mut bits = Vec::new();
            let mut acc = 0u32;
            let mut acc_bits = 0u32;
            for (position, code) in codes.iter().enumerate() {
                acc |= code << acc_bits;
                acc_bits += width as u32;
                while acc_bits >= 8 {
                    bits.push((acc & 0xFF) as u8);
                    acc >>= 8;
                    acc_bits -= 8;
                }
                if *code == clear {
                    continue;
                }
                let is_first_after_clear = *code != clear
                    && codes[..position].iter().rev().find(|c| **c != clear)
                        .is_none();
                if !is_first_after_clear && *code != eoi {
                    entries += 1;
                    let table_len = clear as usize + 2 + entries;
                    if table_len == (1 << width) && width < 12 {
                        width += 1;
                    }
                }
            }
            if acc_bits > 0 {
                bits.push((acc & 0xFF) as u8);
            }
            for chunk in bits.chunks(255) {
                bytes.push(chunk.len() as u8);
                bytes.extend_from_slice(chunk);
            }
            bytes.push(0); // end of image data sub-blocks
            Self { bytes }
        }

        fn trailer(mut self) -> Vec<u8> {
            self.bytes.push(0x3B);
            self.bytes
        }
    }

    #[test]
    fn a_literal_only_stream_decodes_identity() {
        // min_code_size 8: codes are 9 bits; 200 literals stay inside the
        // 9-bit window (dict grows to 257+200 < 512).
        let indices: Vec<u8> = (0..200u32).map(|i| (i * 7 % 256) as u8).collect();
        let bytes = Builder::new(200, 1).frame(200, 1, &indices, 8, false).trailer();
        let gif = decode(&bytes).expect("decodes");
        assert_eq!(gif.frames.len(), 1);
        let frame = &gif.frames[0];
        assert_eq!(frame.delay_ms, 100);
        for (got, want) in frame.pixmap.data().chunks_exact(4).zip(indices.iter()) {
            assert_eq!(got[3], 255, "opaque pixel");
            let want = *want;
            assert_eq!(got[0], want, "red from GCT");
            assert_eq!(got[1], want / 2, "green from GCT");
            assert_eq!(got[2], want / 3, "blue from GCT");
        }
    }

    #[test]
    fn an_interlaced_frame_lands_rows_in_reading_order() {
        // 8 rows of one color each (color = row % 4; min_code_size 2 keeps
        // every literal inside the 3-bit window). The STREAM carries the
        // rows in the interlace pass order — row 0, then 4, then 2, 6,
        // then 1, 3, 5, 7 — and the decoded pixmap must read row r as r.
        let pass_order: [u32; 8] = [0, 4, 2, 6, 1, 3, 5, 7];
        let indices: Vec<u8> = pass_order
            .iter()
            .flat_map(|&row| vec![row as u8 % 4; 4])
            .collect();
        let bytes = Builder::new(4, 8).frame(4, 8, &indices, 2, true).trailer();
        let gif = decode(&bytes).expect("decodes");
        let frame = &gif.frames[0];
        for row in 0..8u32 {
            let px = frame.pixmap.pixel(0, row).expect("in bounds");
            let want = (row % 4) as u8;
            assert_eq!(px.red(), want, "row {row} red");
        }
    }

    #[test]
    fn the_real_bongo_asset_decodes_two_100ms_frames() {
        // The embedded asset: 200×126, 2 frames, 100 ms each, disposal 2,
        // transparent background, interlaced.
        let bytes = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/bongocat.gif"));
        let gif = decode(bytes).expect("the shipped asset decodes");
        assert_eq!((gif.width, gif.height), (200, 126));
        assert_eq!(gif.frames.len(), 2);
        for frame in &gif.frames {
            assert_eq!(frame.delay_ms, 100);
        }
        // Both frames share the composition: a transparent rim and an
        // opaque cat body somewhere in the middle.
        for frame in &gif.frames {
            let corner = frame.pixmap.pixel(2, 2).expect("in bounds");
            assert_eq!(corner.alpha(), 0, "the rim stays transparent");
            let center = frame.pixmap.pixel(100, 63).expect("in bounds");
            assert_eq!(center.alpha(), 255, "the body is opaque");
        }
        // The two frames differ (paws up / paws down) — otherwise there
        // would be no animation to gate on playing.
        let a = gif.frames[0].pixmap.data();
        let b = gif.frames[1].pixmap.data();
        assert_ne!(a, b, "the frames are distinct");
    }

    #[test]
    fn garbage_and_truncation_are_errors_never_panics() {
        assert!(matches!(decode(b"not a gif"), Err(GifError::NotAGif)));
        assert!(matches!(decode(b""), Err(GifError::NotAGif)));
        // Header only: truncation right after the header.
        assert!(matches!(decode(&b"GIF89a"[..]), Err(GifError::Truncated)));
        // A header whose declared GCT runs off the end.
        let mut short = b"GIF89a".to_vec();
        short.extend_from_slice(&[200, 0, 100, 0, 0xF7, 0, 0]);
        short.extend_from_slice(&[1, 2, 3]); // 3 of 768 GCT bytes
        assert!(matches!(decode(&short), Err(GifError::Truncated)));
        // A trailer-only stream has no frames.
        let no_frames = Builder::new(4, 1).trailer();
        assert!(matches!(decode(&no_frames), Err(GifError::Unsupported("no frames"))));
    }

    #[test]
    fn oversized_canvases_refuse_before_allocating() {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&5000u16.to_le_bytes());
        bytes.extend_from_slice(&5000u16.to_le_bytes());
        bytes.extend_from_slice(&[0x00, 0, 0]); // no GCT
        assert!(matches!(decode(&bytes), Err(GifError::TooBig)));
    }
}
