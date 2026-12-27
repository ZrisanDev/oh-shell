//! App-icon loading for the launcher view (F12 T3).
//!
//! Reuses the bar's icon resolver verbatim through `#[path]`: the XDG icon
//! theme hierarchy plus legacy `pixmaps` directories, PNG and SVG, with the
//! resolver's own in-memory cache. Desktop entries carry no SNI
//! `IconPixmap` arrays, so that argument is always empty here. `with_roots`
//! exists so tests pin resolution against fixture roots without touching
//! the process environment.

#[path = "../../../icons.rs"]
mod resolver;

use std::collections::HashMap;
use std::path::PathBuf;

use tiny_skia::Pixmap;

/// Cached desktop-entry icon lookup. Cloning pixmaps out of the cache is
/// cheap relative to rescanning theme directories.
pub struct IconCache {
    resolver: resolver::Resolver,
    cache: HashMap<(String, u32), Option<Pixmap>>,
}

impl IconCache {
    /// Icon roots, theme name and pixmap dirs from the process environment,
    /// exactly like the bar's tray resolver.
    pub fn from_env() -> IconCache {
        Self::wrap(resolver::Resolver::from_env())
    }

    /// Explicit roots for isolated tests: `<root>/<theme>/<size>/apps/*`
    /// under each icon root, then each pixmap dir.
    pub fn with_roots(icon_roots: Vec<PathBuf>, pixmap_dirs: Vec<PathBuf>) -> IconCache {
        Self::wrap(resolver::Resolver::new(icon_roots, "hicolor", pixmap_dirs))
    }

    fn wrap(resolver: resolver::Resolver) -> IconCache {
        Self {
            resolver,
            cache: HashMap::new(),
        }
    }

    /// Resolved icon bitmap for a desktop `Icon=` value (theme name, or an
    /// absolute file path) at `size` device pixels; `None` lets the caller
    /// paint the initial-letter tile.
    pub fn get(&mut self, icon: &str, size: u32) -> Option<Pixmap> {
        if icon.is_empty() {
            return None;
        }
        let key = (icon.to_string(), size);
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let resolved = self.resolver.resolve(&[], icon, size);
        self.cache.insert(key, resolved.clone());
        resolved
    }
}
