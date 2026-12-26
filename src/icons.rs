//! Icon resolution for tray items (F2 T2, spec S2).
//!
//! [`resolve`] turns an SNI item's icon into a `tiny_skia::Pixmap`:
//!
//! 1. `IconPixmap` pixels win when present (nearest size to the hint).
//! 2. Otherwise `IconName` is searched in the XDG icon theme hierarchy
//!    (`$XDG_DATA_HOME/icons`, `~/.icons`, `$XDG_DATA_DIRS/icons`, the current
//!    GTK theme with `hicolor` fallback) and finally in the legacy
//!    `.../pixmaps` directories. Only PNG is supported in v1; SVG is deferred.
//!
//! Resolutions are cached in memory by `(icon identity, size hint)`, including
//! negative results so a missing icon is not re-scanned on every frame.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use tiny_skia::{Pixmap, PremultipliedColorU8};

/// How many resolutions the cache keeps before it is cleared.
const CACHE_LIMIT: usize = 256;

/// A decoded SNI icon bitmap with straight (non-premultiplied) RGBA pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IconPixmap {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` straight-alpha RGBA bytes.
    pub rgba: Vec<u8>,
}

impl IconPixmap {
    /// Validate dimensions and buffer length.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if rgba.len() != expected {
            return None;
        }
        Some(Self {
            width,
            height,
            rgba,
        })
    }

    /// Largest dimension, used as the size of non-square icons.
    pub fn size(&self) -> u32 {
        self.width.max(self.height)
    }
}

/// Global cache-backed entry point used by the tray island.
pub fn resolve(pixmaps: &[IconPixmap], icon_name: &str, size_hint: u32) -> Option<Pixmap> {
    GLOBAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .resolve(pixmaps, icon_name, size_hint)
}

static GLOBAL: LazyLock<Mutex<Resolver>> = LazyLock::new(|| Mutex::new(Resolver::from_env()));

/// Icon lookup state: search paths, current theme and the resolution cache.
#[derive(Debug)]
pub struct Resolver {
    icon_roots: Vec<PathBuf>,
    theme: String,
    pixmap_dirs: Vec<PathBuf>,
    cache: HashMap<CacheKey, Option<Pixmap>>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum CacheKey {
    /// Theme icon name + size hint.
    Name(String, u32),
    /// Hash of the SNI pixmap bytes + size hint.
    Pixmap(u64, u32),
}

impl Resolver {
    pub fn new(icon_roots: Vec<PathBuf>, theme: impl Into<String>, pixmap_dirs: Vec<PathBuf>) -> Self {
        Self {
            icon_roots,
            theme: theme.into(),
            pixmap_dirs,
            cache: HashMap::new(),
        }
    }

    /// Build from the process environment (XDG dirs + GTK icon theme).
    pub fn from_env() -> Self {
        let home = env::var_os("HOME").map(PathBuf::from);
        let data_home = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".local/share")));
        let data_dirs: Vec<PathBuf> = env::var_os("XDG_DATA_DIRS")
            .map(|dirs| env::split_paths(&dirs).collect())
            .unwrap_or_else(|| {
                vec![PathBuf::from("/usr/local/share"), PathBuf::from("/usr/share")]
            });

        let mut icon_roots = Vec::new();
        if let Some(dir) = &data_home {
            icon_roots.push(dir.join("icons"));
        }
        if let Some(dir) = &home {
            icon_roots.push(dir.join(".icons"));
        }
        for dir in &data_dirs {
            icon_roots.push(dir.join("icons"));
        }
        dedup(&mut icon_roots);

        let mut pixmap_dirs = Vec::new();
        if let Some(dir) = &data_home {
            pixmap_dirs.push(dir.join("pixmaps"));
        }
        for dir in &data_dirs {
            pixmap_dirs.push(dir.join("pixmaps"));
        }
        dedup(&mut pixmap_dirs);

        Self::new(icon_roots, detect_theme(), pixmap_dirs)
    }

    /// Resolve an SNI icon to a pixmap, consulting and filling the cache.
    pub fn resolve(
        &mut self,
        pixmaps: &[IconPixmap],
        icon_name: &str,
        size_hint: u32,
    ) -> Option<Pixmap> {
        let size_hint = size_hint.max(1);

        if let Some(icon) = nearest_icon(pixmaps, size_hint) {
            let key = CacheKey::Pixmap(hash_icon(icon), size_hint);
            if let Some(cached) = self.cache.get(&key) {
                return cached.clone();
            }
            let pixmap = pixmap_from_icon(icon);
            self.insert(key, pixmap.clone());
            return pixmap;
        }

        let icon_name = icon_name.trim();
        if icon_name.is_empty() {
            return None;
        }
        let key = CacheKey::Name(icon_name.to_string(), size_hint);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        let pixmap = self.load_named(icon_name, size_hint);
        self.insert(key, pixmap.clone());
        pixmap
    }

    /// Number of cached resolutions (tests only).
    #[cfg(test)]
    fn cache_len(&self) -> usize {
        self.cache.len()
    }

    fn insert(&mut self, key: CacheKey, value: Option<Pixmap>) {
        if self.cache.len() >= CACHE_LIMIT {
            self.cache.clear();
        }
        self.cache.insert(key, value);
    }

    fn load_named(&self, icon_name: &str, size_hint: u32) -> Option<Pixmap> {
        let path = self.find_icon(icon_name, size_hint)?;
        let bytes = fs::read(path).ok()?;
        Pixmap::decode_png(&bytes).ok()
    }

    fn find_icon(&self, icon_name: &str, size_hint: u32) -> Option<PathBuf> {
        // An explicit path is used as-is; tray apps occasionally set IconName
        // to a full file path.
        if icon_name.contains('/') {
            let path = PathBuf::from(icon_name);
            if path.is_file() {
                return Some(path);
            }
        }
        let base = icon_name.strip_suffix(".png").unwrap_or(icon_name);

        let mut themes: Vec<&str> = vec![self.theme.as_str()];
        if self.theme != "hicolor" {
            themes.push("hicolor");
        }
        for theme in themes {
            for root in &self.icon_roots {
                let dir = root.join(theme);
                if !dir.is_dir() {
                    continue;
                }
                if let Some(path) = nearest_png(&dir, base, size_hint) {
                    return Some(path);
                }
            }
        }

        for dir in &self.pixmap_dirs {
            if let Some(path) = nearest_png(dir, base, size_hint) {
                return Some(path);
            }
        }
        None
    }
}

/// Pick the icon whose largest dimension is nearest to `hint`; ties go to the
/// larger icon (downscaling looks better than upscaling).
fn nearest_icon(icons: &[IconPixmap], hint: u32) -> Option<&IconPixmap> {
    icons
        .iter()
        .min_by_key(|icon| (icon.size().abs_diff(hint), std::cmp::Reverse(icon.size())))
}

/// Convert straight RGBA to tiny-skia's premultiplied pixel format.
fn pixmap_from_icon(icon: &IconPixmap) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(icon.width, icon.height)?;
    for (target, source) in pixmap.pixels_mut().iter_mut().zip(icon.rgba.chunks_exact(4)) {
        let alpha = source[3];
        let premultiply = |channel: u8| {
            ((channel as u16 * alpha as u16 + 127) / 255) as u8
        };
        *target = PremultipliedColorU8::from_rgba(
            premultiply(source[0]),
            premultiply(source[1]),
            premultiply(source[2]),
            alpha,
        )?;
    }
    Some(pixmap)
}

fn hash_icon(icon: &IconPixmap) -> u64 {
    let mut hasher = DefaultHasher::new();
    icon.width.hash(&mut hasher);
    icon.height.hash(&mut hasher);
    icon.rgba.hash(&mut hasher);
    hasher.finish()
}

/// Best PNG under `dir` named `<name>.png`, by size distance to `hint`.
fn nearest_png(dir: &Path, name: &str, hint: u32) -> Option<PathBuf> {
    let file_name = format!("{name}.png");
    let mut best: Option<(u32, u32, PathBuf)> = None;
    for path in png_files_named(dir, &file_name) {
        let size = path_size_hint(&path)
            .or_else(|| fs::read(&path).ok().and_then(|bytes| png_dimensions(&bytes)).map(|(w, h)| w.max(h)))
            .unwrap_or(0);
        let distance = size.abs_diff(hint);
        let better = match &best {
            None => true,
            Some((best_distance, best_size, _)) => {
                distance < *best_distance || (distance == *best_distance && size > *best_size)
            }
        };
        if better {
            best = Some((distance, size, path));
        }
    }
    best.map(|(_, _, path)| path)
}

fn png_files_named(dir: &Path, file_name: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk(dir, file_name, &mut files);
    files
}

fn walk(dir: &Path, file_name: &str, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk(&path, file_name, files);
        } else if path.file_name().and_then(|name| name.to_str()) == Some(file_name) {
            files.push(path);
        }
    }
}

/// Size encoded in a theme path component such as `24x24`, `24x24@2` or `48`.
fn path_size_hint(path: &Path) -> Option<u32> {
    path.components().find_map(|component| {
        component
            .as_os_str()
            .to_str()
            .and_then(parse_size_component)
    })
}

fn parse_size_component(text: &str) -> Option<u32> {
    let head = text.split('@').next()?;
    match head.split_once('x') {
        Some((width, height)) => {
            let width: u32 = width.parse().ok()?;
            let height: u32 = height.parse().ok()?;
            Some(width.max(height))
        }
        None if !head.is_empty() && head.chars().all(|c| c.is_ascii_digit()) => head.parse().ok(),
        None => None,
    }
}

/// Width/height from a PNG IHDR chunk without decoding the image.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24
        || &bytes[..8] != b"\x89PNG\r\n\x1a\n"
        || &bytes[12..16] != b"IHDR"
    {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

fn dedup(paths: &mut Vec<PathBuf>) {
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
}

fn detect_theme() -> String {
    let config_home = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    if let Some(config_home) = config_home {
        for relative in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
            if let Ok(text) = fs::read_to_string(config_home.join(relative)) {
                if let Some(theme) = ini_value(&text, "gtk-icon-theme-name") {
                    return theme;
                }
            }
        }
    }
    "hicolor".to_string()
}

fn ini_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            return Some(value.trim().trim_matches('"').to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempTree(PathBuf);

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_tree(tag: &str) -> TempTree {
        let unique = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "oh-shell-icons-{}-{tag}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp tree");
        TempTree(path)
    }

    fn write_png(path: &Path, width: u32, height: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture dirs");
        }
        let mut pixmap = Pixmap::new(width, height).expect("pixmap");
        for pixel in pixmap.pixels_mut() {
            *pixel = PremultipliedColorU8::from_rgba(10, 20, 30, 255).expect("opaque color");
        }
        pixmap.save_png(path).expect("write fixture png");
    }

    fn resolver(root: &Path, theme: &str) -> Resolver {
        Resolver::new(vec![root.to_path_buf()], theme, Vec::new())
    }

    #[test]
    fn png_dimensions_reads_ihdr() {
        let tree = temp_tree("header");
        let path = tree.0.join("icon.png");
        write_png(&path, 7, 5);
        let bytes = fs::read(path).unwrap();
        assert_eq!(png_dimensions(&bytes), Some((7, 5)));
        assert_eq!(png_dimensions(b"not a png"), None);
        assert_eq!(png_dimensions(&bytes[..10]), None);
    }

    #[test]
    fn size_components_are_parsed() {
        assert_eq!(parse_size_component("24x24"), Some(24));
        assert_eq!(parse_size_component("48x32"), Some(48));
        assert_eq!(parse_size_component("24x24@2"), Some(24));
        assert_eq!(parse_size_component("32"), Some(32));
        assert_eq!(parse_size_component("scalable"), None);
        assert_eq!(parse_size_component(""), None);
        assert_eq!(
            path_size_hint(Path::new("/usr/share/icons/Adwaita/24x24/apps/foo.png")),
            Some(24)
        );
    }

    #[test]
    fn nearest_theme_size_is_selected() {
        let tree = temp_tree("nearest");
        let theme = tree.0.join("TestTheme");
        write_png(&theme.join("16x16/apps/foo.png"), 16, 16);
        write_png(&theme.join("24x24/apps/foo.png"), 24, 24);
        write_png(&theme.join("48x48/apps/foo.png"), 48, 48);

        let mut resolver = resolver(&tree.0, "TestTheme");
        let icon = resolver.resolve(&[], "foo", 20).expect("nearest icon");
        assert_eq!((icon.width(), icon.height()), (24, 24));

        let icon = resolver.resolve(&[], "foo", 40).expect("nearest icon");
        assert_eq!((icon.width(), icon.height()), (48, 48));
    }

    #[test]
    fn hicolor_is_the_fallback_theme() {
        let tree = temp_tree("hicolor");
        write_png(&tree.0.join("hicolor/32x32/apps/bar.png"), 32, 32);

        let mut resolver = resolver(&tree.0, "MissingTheme");
        let icon = resolver.resolve(&[], "bar", 18).expect("hicolor fallback");
        assert_eq!((icon.width(), icon.height()), (32, 32));
    }

    #[test]
    fn legacy_pixmaps_directory_is_the_last_fallback() {
        let tree = temp_tree("pixmaps");
        let icons = tree.0.join("icons");
        let pixmaps = tree.0.join("pixmaps");
        fs::create_dir_all(&icons).unwrap();
        write_png(&pixmaps.join("baz.png"), 20, 20);

        let mut resolver = Resolver::new(vec![icons], "TestTheme", vec![pixmaps]);
        let icon = resolver.resolve(&[], "baz", 18).expect("pixmaps fallback");
        assert_eq!((icon.width(), icon.height()), (20, 20));
    }

    #[test]
    fn missing_icons_are_none_and_cached() {
        let tree = temp_tree("missing");
        let mut resolver = resolver(&tree.0, "TestTheme");
        assert!(resolver.resolve(&[], "nope", 18).is_none());
        assert!(resolver.resolve(&[], "nope", 18).is_none());
        assert_eq!(resolver.cache_len(), 1, "negative result is cached");
    }

    #[test]
    fn repeated_lookups_hit_the_cache() {
        let tree = temp_tree("cache");
        write_png(&tree.0.join("TestTheme/16x16/apps/foo.png"), 16, 16);
        let mut resolver = resolver(&tree.0, "TestTheme");
        assert!(resolver.resolve(&[], "foo", 16).is_some());
        assert!(resolver.resolve(&[], "foo", 16).is_some());
        assert_eq!(resolver.cache_len(), 1);
    }

    #[test]
    fn sni_pixmap_wins_over_icon_name_and_nearest_size_is_used() {
        let tree = temp_tree("sni");
        write_png(&tree.0.join("TestTheme/16x16/apps/foo.png"), 16, 16);
        let mut resolver = resolver(&tree.0, "TestTheme");

        let small = IconPixmap::new(8, 8, vec![255; 8 * 8 * 4]).unwrap();
        let large = IconPixmap::new(32, 32, vec![255; 32 * 32 * 4]).unwrap();
        let icon = resolver
            .resolve(&[small, large], "foo", 24)
            .expect("pixmap source");
        assert_eq!((icon.width(), icon.height()), (32, 32));
    }

    #[test]
    fn rgba_is_premultiplied_for_tiny_skia() {
        let mut resolver = Resolver::new(Vec::new(), "hicolor", Vec::new());
        let icon = IconPixmap::new(1, 1, vec![255, 0, 0, 128]).unwrap();
        let pixmap = resolver.resolve(&[icon], "", 1).expect("pixmap");
        let pixel = pixmap.pixels()[0];
        assert_eq!(pixel.alpha(), 128);
        assert_eq!(pixel.red(), 128, "255 * 128 / 255");
        assert_eq!(pixel.green(), 0);
        assert_eq!(pixel.blue(), 0);
    }

    #[test]
    fn ini_values_are_read() {
        let text = "# comment\n[Settings]\ngtk-icon-theme-name=Adwaita\n";
        assert_eq!(ini_value(text, "gtk-icon-theme-name"), Some("Adwaita".to_string()));
        assert_eq!(ini_value(text, "missing"), None);
        assert_eq!(ini_value("no equals sign", "x"), None);
    }
}
