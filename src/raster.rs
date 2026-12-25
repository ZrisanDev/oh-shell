//! Hinted glyph rasterization through FreeType — the same engine and hinting
//! model Qt (quickshell) and GTK use on Linux.
//!
//! cosmic-text shapes and positions; FreeType renders each glyph with
//! `FT_LOAD_TARGET_LIGHT` (vertical-only hint snapping, the `hintslight`
//! style fontconfig defaults to). This is what makes 12px UI text crisp:
//! stems snap to the pixel grid instead of straddling two columns with
//! 50% gray, which is how unhinted outline rasterizers look "soft".

use std::collections::HashMap;
use std::path::PathBuf;

use freetype::face::LoadFlag;
use freetype::Library;

/// One rasterized, hinted glyph: 8-bit coverage plus FreeType's placement
/// (left = offset from pen x, top = offset above baseline).
pub struct HintedGlyph {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub top: i32,
    pub coverage: Vec<u8>,
}

/// FreeType library plus a per-(file, face-index) face cache. Not `Sync`:
/// all rasterization happens on the event-loop thread.
pub struct HintedRaster {
    #[allow(dead_code)]
    library: Library,
    faces: HashMap<(PathBuf, u32), freetype::Face>,
}

impl HintedRaster {
    pub fn new() -> Result<Self, freetype::Error> {
        Ok(Self { library: Library::init()?, faces: HashMap::new() })
    }

    /// Rasterizes `glyph_id` at `pixel_size` with light hinting.
    pub fn glyph(
        &mut self,
        path: &PathBuf,
        face_index: u32,
        glyph_id: u16,
        pixel_size: u32,
    ) -> Option<HintedGlyph> {
        let face = match self.faces.entry((path.clone(), face_index)) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                match self.library.new_face(path, face_index as isize) {
                    Ok(face) => e.insert(face),
                    Err(_) => return None,
                }
            }
        };

        // 26.6 fixed point: pixel_size << 6; 72dpi so "point" == "pixel".
        if face.set_char_size(0, (pixel_size << 6) as isize, 72, 72).is_err() {
            return None;
        }
        if face.load_glyph(glyph_id as u32, LoadFlag::RENDER | LoadFlag::TARGET_LIGHT).is_err() {
            return None;
        }
        let slot = face.glyph();
        let bitmap = slot.bitmap();
        let width = bitmap.width() as usize;
        let height = bitmap.rows() as usize;
        let data = bitmap.buffer().to_vec();
        if data.len() != width * height {
            return None;
        }
        Some(HintedGlyph {
            width,
            height,
            left: slot.bitmap_left(),
            top: slot.bitmap_top(),
            coverage: data,
        })
    }
}
