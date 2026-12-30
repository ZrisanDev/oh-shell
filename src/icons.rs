//! Icon resolution for tray items (F2 T2, spec S2).
//!
//! [`resolve`] turns an SNI item's icon into a `tiny_skia::Pixmap`:
//!
//! 1. `IconPixmap` pixels win when present (nearest size to the hint).
//! 2. Otherwise `IconName` is searched in the XDG icon theme hierarchy
//!    (`$XDG_DATA_HOME/icons`, `~/.icons`, `$XDG_DATA_DIRS/icons`, the current
//!    GTK theme with `hicolor` fallback), then in the unthemed XDG
//!    fallbacks — files installed DIRECTLY in an icons root (distro logos
//!    ship that way: /usr/share/icons/cachyos.svg on CachyOS, S23) — and
//!    finally in the legacy `.../pixmaps` directories. Both PNG and SVG are
//!    supported, including the `scalable/` directories used by vector icon
//!    themes.
//!
//! Resolutions are cached in memory by `(icon identity, size hint)`, including
//! negative results so a missing icon is not re-scanned on every frame. SVGs
//! are rendered at the requested size, so their cache entry is size-specific
//! like every other entry.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use tiny_skia::{Pixmap, PremultipliedColorU8};

/// How many resolutions the cache keeps before it is cleared. Small on
/// purpose (F8 S2): each entry is a full pixmap and the desktop resolves
/// at most a few dozen icons (tray items + focused apps).
const CACHE_LIMIT: usize = 64;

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
        let bytes = fs::read(&path).ok()?;
        if is_svg(&path) {
            render_svg(&bytes, size_hint)
        } else {
            Pixmap::decode_png(&bytes).ok()
        }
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
        let base = icon_name
            .strip_suffix(".png")
            .or_else(|| icon_name.strip_suffix(".svg"))
            .unwrap_or(icon_name);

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
                if let Some(path) = best_icon_file(&dir, base, size_hint) {
                    return Some(path);
                }
            }
        }

        // The XDG unthemed fallbacks sit between the themes and the
        // legacy pixmaps directories (S23): distro logos ship as flat
        // files directly in an icons root — /usr/share/icons/cachyos.svg
        // on CachyOS — outside every theme directory. FLAT files only:
        // a recursive walk here would re-enter the theme directories
        // just searched and let an arbitrary installed theme outrank
        // hicolor.
        for root in &self.icon_roots {
            if let Some(path) = best_flat_icon_file(root, base, size_hint) {
                return Some(path);
            }
        }

        for dir in &self.pixmap_dirs {
            if let Some(path) = best_icon_file(dir, base, size_hint) {
                return Some(path);
            }
        }
        None
    }
}

/// Best FLAT icon file directly inside `dir` named `<name>.png` or
/// `<name>.svg` — the unthemed XDG fallback (`/usr/share/icons/<name>.svg`,
/// S23). Unlike [`best_icon_file`] this never descends into subdirectories:
/// a theme directory's contents belong to the theme lookups that already
/// ran, and a walk here would let them answer twice.
fn best_flat_icon_file(dir: &Path, name: &str, hint: u32) -> Option<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return None;
    };
    let mut candidates: Vec<Candidate> = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_stem().and_then(|stem| stem.to_str()) == Some(name)
                && matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("png" | "svg")
                )
        })
        .filter_map(|path| candidate(path, hint))
        .collect();
    candidates.sort_by(|a, b| a.rank().cmp(&b.rank()));
    candidates.into_iter().next().map(|best| best.path)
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

/// Icon file format. Order matters: `Raster` sorts before `Svg` so a raster
/// wins at equal size distance (see [`Candidate::rank`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Raster,
    Svg,
}

/// One icon file that could satisfy a name lookup.
#[derive(Clone, Debug)]
struct Candidate {
    path: PathBuf,
    kind: Kind,
    /// Nominal size: the size component of the theme directory (`24x24`,
    /// `48x48@2`, `scalable`) or the PNG header. 0 when unknown.
    size: u32,
    /// Distance to the requested size; scalable SVGs always match exactly.
    distance: u32,
}

impl Candidate {
    /// Sort key; lower is better. Ties fall back to the path so the result is
    /// independent of directory iteration order.
    fn rank(&self) -> (u32, Kind, Reverse<u32>, &Path) {
        (self.distance, self.kind, Reverse(self.size), &self.path)
    }
}

/// Best icon file under `dir` named `<name>.png` or `<name>.svg`.
///
/// Size-selection rule (deterministic, documented once here):
///
/// 1. A raster whose size equals the hint wins outright.
/// 2. Otherwise a scalable SVG wins: it is rendered at exactly the requested
///    size, while a raster would have to be rescaled. SVGs are treated as an
///    exact match at any size because `scalable/` icons carry no fixed size.
/// 3. With rasters only, the nearest size wins; ties go to the larger icon
///    (downscaling looks better than upscaling), mirroring the SNI pixmap rule.
/// 4. Any remaining tie is broken by the path, so the choice never depends on
///    `readdir` order.
///
/// This mirrors GTK's behaviour: exact size match first, then the scalable
/// vector icon, then the nearest raster.
fn best_icon_file(dir: &Path, name: &str, hint: u32) -> Option<PathBuf> {
    let mut candidates: Vec<Candidate> = icon_files_named(dir, name)
        .into_iter()
        .filter_map(|path| candidate(path, hint))
        .collect();
    candidates.sort_by(|a, b| a.rank().cmp(&b.rank()));
    candidates.into_iter().next().map(|best| best.path)
}

fn candidate(path: PathBuf, hint: u32) -> Option<Candidate> {
    let kind = match path.extension().and_then(|extension| extension.to_str())? {
        "png" => Kind::Raster,
        "svg" => Kind::Svg,
        _ => return None,
    };
    let size = path_size_hint(&path)
        .or_else(|| match kind {
            Kind::Raster => fs::read(&path)
                .ok()
                .and_then(|bytes| png_dimensions(&bytes))
                .map(|(width, height)| width.max(height)),
            // A scalable SVG has no intrinsic size; the size component of its
            // directory only serves as a tie-breaker.
            Kind::Svg => None,
        })
        .unwrap_or(0);
    let distance = match kind {
        Kind::Raster => size.abs_diff(hint),
        Kind::Svg => 0,
    };
    Some(Candidate {
        path,
        kind,
        size,
        distance,
    })
}

fn icon_files_named(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk(dir, name, &mut files);
    files
}

fn walk(dir: &Path, name: &str, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk(&path, name, files);
        } else {
            let matches = path.file_stem().and_then(|stem| stem.to_str()) == Some(name)
                && matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("png" | "svg")
                );
            if matches {
                files.push(path);
            }
        }
    }
}

fn is_svg(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("svg")
}

/// Render SVG bytes into a pixmap fitted to a `size` x `size` box.
///
/// The aspect ratio is preserved, so non-square artwork keeps its shape. Only
/// the vector subset of SVG is available: this build disables resvg's optional
/// text, embedded-raster and svgz features, which tray icons do not need.
fn render_svg(bytes: &[u8], size: u32) -> Option<Pixmap> {
    let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default()).ok()?;
    let artwork = tree.size();
    let (width, height) = (artwork.width(), artwork.height());
    if !(width > 0.0 && height > 0.0) {
        return None;
    }
    let scale = (size as f32 / width).min(size as f32 / height);
    let target_width = ((width * scale).round() as u32).max(1);
    let target_height = ((height * scale).round() as u32).max(1);
    let mut pixmap = Pixmap::new(target_width, target_height)?;
    // resvg 0.49 draws through the same tiny-skia 0.12 that this crate uses,
    // so no pixel conversion between versions is needed.
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(pixmap)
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

    /// Write a minimal SVG: a solid rectangle covering the whole viewBox.
    fn write_svg(path: &Path, width: u32, height: u32, fill: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture dirs");
        }
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}"><rect width="{width}" height="{height}" fill="{fill}"/></svg>"#
        );
        fs::write(path, svg).expect("write fixture svg");
    }

    fn center_pixel(pixmap: &Pixmap) -> PremultipliedColorU8 {
        let (x, y) = (pixmap.width() / 2, pixmap.height() / 2);
        pixmap.pixels()[(y * pixmap.width() + x) as usize]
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
    fn an_unthemed_icon_root_file_is_the_xdg_fallback() {
        // S23: distro logos ship as files DIRECTLY in an icons root —
        // /usr/share/icons/cachyos.svg on CachyOS — outside every theme
        // directory. After the theme and hicolor lookups miss, the
        // unthemed flat fallbacks must resolve them, before the legacy
        // pixmaps directories.
        let tree = temp_tree("unthemed");
        write_svg(&tree.0.join("distro-logo.svg"), 24, 24, "#123456");

        let mut resolver = resolver(&tree.0, "TestTheme");
        let icon = resolver
            .resolve(&[], "distro-logo", 22)
            .expect("the unthemed root file resolves");
        assert_eq!((icon.width(), icon.height()), (22, 22), "the svg renders at the hint");
    }

    #[test]
    fn the_theme_outranks_the_unthemed_root_which_outranks_pixmaps() {
        // The fallback order stays the XDG one: current theme, hicolor,
        // unthemed flat icons-root files, legacy pixmaps — so an
        // installed theme icon never loses to a root-level file, and a
        // pixmaps raster never beats the vector original.
        let tree = temp_tree("priority");
        let icons = tree.0.join("icons");
        let pixmaps = tree.0.join("pixmaps");
        write_png(&pixmaps.join("logo.png"), 20, 20);
        write_svg(&icons.join("logo.svg"), 24, 24, "#111111");
        write_svg(&icons.join("TestTheme/16x16/apps/logo.svg"), 16, 16, "#222222");

        let mut resolver = Resolver::new(vec![icons], "TestTheme", vec![pixmaps]);
        let icon = resolver.resolve(&[], "logo", 16).expect("themed icon");
        assert_eq!((icon.width(), icon.height()), (16, 16), "the theme wins first");
        assert_eq!(center_pixel(&icon).demultiply().red(), 0x22);

        let tree2 = temp_tree("priority2");
        let icons2 = tree2.0.join("icons");
        let pixmaps2 = tree2.0.join("pixmaps");
        write_png(&pixmaps2.join("solo.png"), 20, 20);
        write_svg(&icons2.join("solo.svg"), 24, 24, "#333333");
        let mut resolver2 = Resolver::new(vec![icons2], "TestTheme", vec![pixmaps2]);
        let icon2 = resolver2.resolve(&[], "solo", 22).expect("unthemed icon");
        assert_eq!((icon2.width(), icon2.height()), (22, 22), "the flat root wins before pixmaps");
        assert_eq!(center_pixel(&icon2).demultiply().red(), 0x33);
    }

    #[test]
    fn the_real_distro_logo_resolves_on_this_installation() {
        // S23 live evidence, read-only: this machine is CachyOS —
        // /etc/os-release LOGO=cachyos, ID=cachyos — and ships the logo
        // flat in the icons root, /usr/share/icons/cachyos.svg. Skipped
        // elsewhere: the assertions need exactly these files.
        if !Path::new("/usr/share/icons/cachyos.svg").is_file()
            || !Path::new("/etc/os-release").is_file()
        {
            return;
        }
        let os_release = fs::read_to_string("/etc/os-release").unwrap();
        assert!(os_release.lines().any(|line| line.starts_with("LOGO=")), "LOGO= present");

        let mut resolver = Resolver::from_env();
        let icon = resolver
            .resolve(&[], "cachyos", 64)
            .expect("the real distro logo resolves through the unthemed fallback");
        assert_eq!((icon.width(), icon.height()), (64, 64), "rendered at the rail hint");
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

    #[test]
    fn svg_in_scalable_directory_resolves_and_renders() {
        let tree = temp_tree("svg");
        write_svg(&tree.0.join("TestTheme/scalable/apps/foo.svg"), 16, 16, "#ff0000");

        let mut resolver = resolver(&tree.0, "TestTheme");
        let icon = resolver.resolve(&[], "foo", 24).expect("svg icon");
        assert_eq!((icon.width(), icon.height()), (24, 24), "rendered at the hint");
        let pixel = center_pixel(&icon);
        assert_eq!(
            (pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()),
            (255, 0, 0, 255),
            "the red rectangle is visible in the rendered pixels"
        );
    }

    #[test]
    fn svg_keeps_its_aspect_ratio() {
        let tree = temp_tree("svg-aspect");
        write_svg(&tree.0.join("TestTheme/scalable/apps/wide.svg"), 16, 8, "#0000ff");

        let mut resolver = resolver(&tree.0, "TestTheme");
        let icon = resolver.resolve(&[], "wide", 24).expect("svg icon");
        assert_eq!((icon.width(), icon.height()), (24, 12));
    }

    #[test]
    fn exact_raster_size_wins_over_svg() {
        let tree = temp_tree("svg-vs-raster");
        let theme = tree.0.join("TestTheme");
        write_png(&theme.join("24x24/apps/foo.png"), 24, 24);
        write_svg(&theme.join("scalable/apps/foo.svg"), 16, 16, "#00ff00");

        let mut resolver = resolver(&tree.0, "TestTheme");
        let icon = resolver.resolve(&[], "foo", 24).expect("icon");
        assert_eq!((icon.width(), icon.height()), (24, 24));
        let pixel = center_pixel(&icon);
        assert_eq!(
            (pixel.red(), pixel.green(), pixel.blue()),
            (10, 20, 30),
            "the exact-size raster fixture wins, not the green svg"
        );
    }

    #[test]
    fn scalable_svg_wins_over_inexact_raster() {
        let tree = temp_tree("svg-inexact");
        let theme = tree.0.join("TestTheme");
        write_png(&theme.join("24x24/apps/foo.png"), 24, 24);
        write_svg(&theme.join("scalable/apps/foo.svg"), 16, 16, "#00ff00");

        let mut resolver = resolver(&tree.0, "TestTheme");
        let icon = resolver.resolve(&[], "foo", 16).expect("icon");
        assert_eq!((icon.width(), icon.height()), (16, 16));
        let pixel = center_pixel(&icon);
        assert_eq!(
            (pixel.red(), pixel.green(), pixel.blue()),
            (0, 255, 0),
            "the scalable svg renders crisply at the hint"
        );
    }

    #[test]
    fn svg_is_cached_per_size() {
        let tree = temp_tree("svg-cache");
        write_svg(&tree.0.join("TestTheme/scalable/apps/foo.svg"), 16, 16, "#ff0000");

        let mut resolver = resolver(&tree.0, "TestTheme");
        assert!(resolver.resolve(&[], "foo", 16).is_some());
        assert!(resolver.resolve(&[], "foo", 16).is_some());
        assert_eq!(resolver.cache_len(), 1, "same size reuses the entry");
        let icon = resolver.resolve(&[], "foo.svg", 32).expect("suffix is stripped");
        assert_eq!((icon.width(), icon.height()), (32, 32));
        assert_eq!(resolver.cache_len(), 2, "a different size renders again");
    }
}
