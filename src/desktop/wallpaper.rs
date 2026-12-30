//! F16 T5 (S6): the wallpaper pin.
//!
//! Three halves, one module:
//!
//! - **Scan + thumbnails** (the `>wallpaper` carousel's data): the
//!   wallpapers folder lists image files (bounded count, no recursion),
//!   and each thumbnail decodes OFF the event loop on this module's one
//!   worker thread through the shell's own bounded PNG/JPEG pipeline
//!   ([`crate::artwork`]), sized to [`THUMB_BOX`] — bounded in size and
//!   count, and the memory returns when the drawer closes (the cache
//!   lives in the frame and clears with it).
//! - **The pick flow** (the user's L4 decision — "Fijar el elegido"):
//!   only on a pick, and in this order — the image must exist, swaybg
//!   must be available, THEN `systemctl --user stop` the user's
//!   `wallpapers-rotate.service` IF it is active (never disable, never
//!   edit), THEN draw with `swaybg -m fill` replacing only the swaybg
//!   processes oh-shell itself started, then persist the pick under
//!   `$XDG_STATE_HOME/oh-shell`. The startup pin re-applies a persisted
//!   pick the same way, so it survives a reboot. Missing binaries or a
//!   missing image degrade with a log and no crash — and never leave the
//!   user without a wallpaper: no swaybg, no image → the service keeps
//!   running untouched.
//! - **The theme derivation** (S6, S20): `matugen image --dry-run --prefer
//!   lightness -j hex -m <mode> <image>` (argument arrays, never a shell;
//!   killed after a bounded wait), parsed from matugen 4.2's real JSON
//!   and mapped onto every color token the desktop renderers read. The
//!   MODE is the image's own: the pick's one decode also measures mean
//!   luminance — a dark image derives the dark scheme (a tinted dark
//!   surface-container paper), a light one the light scheme (the tinted
//!   primary container as the perceived paper) — and the mapping is
//!   contrast-ENFORCED: every ink-on-its-surface pair the renderers draw
//!   ends at WCAG >= 4.5:1, ink side only, so the image's colour stays
//!   in the background. No matugen or a failed run: the wallpaper still
//!   applies, the theme stays.
//!
//! Every process call uses argument arrays and runs on the worker —
//! never the event loop, never a shell. Tests drive everything through
//! fake executables and temp state: the real service, wallpaper, config
//! and state dir are never touched.

use std::io::Read as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The wallpapers folder the `>wallpaper` carousel scans when the config
/// does not override it (S26: the shell's own folder under `$HOME`, the
/// one `oh-shell-setup` creates — the user's images travel privately,
/// nothing ships in it).
pub fn default_wallpapers_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("oh-shell/wallpapers"))
}

/// The pre-S26 default (`~/Pictures/Wallpapers`): no longer the default,
/// but still probed as the fallback so an existing setup keeps working
/// until images land in the new folder (a legacy folder with images wins
/// only while the new one holds none).
pub fn legacy_wallpapers_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Pictures/Wallpapers"))
}

/// The user's rotation service (their own setup — stopped ONLY on a
/// pick, only while active, never disabled, never edited).
pub const ROTATE_SERVICE: &str = "wallpapers-rotate.service";

/// Bounded scan: at most this many entries leave one folder listing.
pub const SCAN_MAX: usize = 256;

/// The thumbnail box in device px: decoded wallpapers fit into this
/// square before they become cached results (bounded size — a 4K image
/// lands as ≤ 768px thumb; the carousel draws at ≤ 377 logical px, so
/// the box holds the shell's integer scales 1–2 crisply and stays
/// legible past that at a bounded cost).
pub const THUMB_BOX: u32 = 768;

/// The matugen run's bounded wait before the worker kills it (an image
/// analysis, not a service — seconds, not minutes).
const MATUGEN_TIMEOUT: Duration = Duration::from_secs(20);

/// A systemctl query/stop/start is a user-service request: bounded too,
/// so a wedged manager can never wedge the wallpaper worker.
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a freshly started swaybg must stay alive before it is trusted
/// (a crash-on-start binary is a failed draw, not a wallpaper).
const READY_GRACE: Duration = Duration::from_millis(150);

/// Bounded captured stdout: matugen's JSON is a few KiB; anything past
/// this is not a palette and must not grow the worker's memory.
const MATUGEN_OUTPUT_MAX: u64 = 1024 * 1024;

/// Resolves the wallpapers folder for a scan: the configured dir
/// (`~`-expanded) when set — never a fallback, the user's own choice wins
/// even while it holds nothing — else the default pair through
/// [`resolve_default_wallpapers_dir`]. `None` = no usable HOME.
pub fn wallpapers_dir(configured: Option<&str>) -> Option<PathBuf> {
    match configured {
        Some(dir) if !dir.is_empty() => {
            if let Some(rest) = dir.strip_prefix("~/") {
                let home = std::env::var_os("HOME")?;
                return Some(absolute_path(&PathBuf::from(home).join(rest)));
            }
            Some(absolute_path(Path::new(dir)))
        }
        _ => {
            let new = default_wallpapers_dir()?;
            Some(resolve_default_wallpapers_dir(
                &new,
                legacy_wallpapers_dir().as_deref(),
            ))
        }
    }
}

/// Picks between the two default folders (a configured dir never gets
/// here): the new default when it already holds a usable image, else the
/// legacy folder while IT holds one (existing setups keep working), else
/// the new default — the empty state must name the folder to fill.
/// Probes are the scan's own bounded listing, so "usable" means exactly
/// what the carousel would show.
pub fn resolve_default_wallpapers_dir(new: &Path, legacy: Option<&Path>) -> PathBuf {
    if !scan_wallpaper_dir(new).is_empty() {
        return new.to_path_buf();
    }
    match legacy {
        Some(legacy) if !scan_wallpaper_dir(legacy).is_empty() => legacy.to_path_buf(),
        _ => new.to_path_buf(),
    }
}

/// Makes a path absolute before it is handed to a process argument.
///
/// A relative wallpaper dir (or file) starting with `-` would otherwise be
/// parsed as an option by swaybg/matugen; an absolute path can never be.
/// Best effort: if the cwd is unavailable the path is left as given.
pub fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Image file names the scan lists (the decoders' own formats: the
/// shell's [`crate::artwork`] pipeline decodes PNG and JPEG only, so
/// anything else would just render the placeholder).
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg"];

// ---------------------------------------------------------------------------
// Scan + thumbnails (pure helpers, the worker's building blocks)
// ---------------------------------------------------------------------------

/// Lists the folder's images: top level only (a bounded listing of a
/// known dir — the carousel is one folder, not a recursive crawl),
/// regular files with an image extension, sorted by file name, capped
/// at [`SCAN_MAX`]. A missing or unreadable folder scans empty.
pub fn scan_wallpaper_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let Ok(file_type) = entry.file_type() else {
                return false;
            };
            // `is_file` follows nothing: read_dir entries already carry
            // the type; symlinks are skipped (the tray rasters' rule).
            file_type.is_file()
        })
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort_by_key(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    paths.truncate(SCAN_MAX);
    paths
}

/// Decodes one wallpaper file into a bounded thumbnail through the
/// shell's own pipeline (symlink-refusing bounded read, PNG/JPEG-only,
/// header-first size caps — no new image crate). `Err` on anything that
/// is not a decodable image: the carousel shows its placeholder.
pub fn decode_thumbnail_file(path: &Path) -> Result<tiny_skia::Pixmap, crate::artwork::ArtworkError> {
    // F17 T11 S15: the carousel's own bounds, looser than the network
    // cover path — the real wallpapers folder holds 4K/8K PNGs and large
    // JPEGs the cover caps reject wholesale (the placeholder painted for
    // most of the carousel). Still bounded: see `THUMB_MAX_PIXELS`.
    // F17 memory task: JPEGs decode through zune-jpeg's reduced-IDCT
    // path at the coarsest ratio whose output still covers `THUMB_BOX`
    // — the 58 MP corpus file decodes as 1218×750 (~4 MB of decode
    // buffers) instead of full size (~409 MB), and the pick flow's
    // validity gate (`apply_pick`) rides the same cheaper decode. The
    // thumbnail is refitted to the box afterwards, so the reduced
    // decode is visually free; PNG has no reduced decode and keeps its
    // full-size bounded decode.
    crate::artwork::read_local_thumbnail(path, THUMB_BOX)
        .map(|pixmap| crate::artwork::fit_pixmap_into(pixmap, THUMB_BOX))
}

// ---------------------------------------------------------------------------
// Binary resolution (argument-array spawns; never a shell)
// ---------------------------------------------------------------------------

/// Resolves a program name to an executable path using ONLY the given
/// `PATH`-style value (pure — no ambient env read, so tests pin it): an
/// absolute or relative path is used as-is when it exists, a bare name
/// is searched on `path_var`. Missing → `None`, and every caller
/// degrades instead of guessing.
pub fn resolve_binary(name: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        // A path (absolute or relative): existence is the whole check.
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    path_var
        .to_str()?
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .find_map(|dir| {
            let full = dir.join(name);
            full.is_file().then_some(full)
        })
}

fn path_env() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The pick flow
// ---------------------------------------------------------------------------

/// Everything the flow needs from the outside, so tests point every
/// binary at a fake and the state at a temp dir. Production builds this
/// once from the ambient environment (see [`PickEnv::production`]).
#[derive(Clone, Debug)]
pub struct PickEnv {
    /// The swaybg binary; `None` = unavailable (the pick then draws
    /// nothing and stops nothing).
    pub swaybg: Option<PathBuf>,
    /// The systemctl binary; `None` = unavailable (the service is left
    /// as it is, the draw still happens).
    pub systemctl: Option<PathBuf>,
    /// The matugen binary; `None` = unavailable (the theme stays).
    pub matugen: Option<PathBuf>,
    /// The user's rotation service name (their setup's own unit).
    pub service: String,
    /// The persisted pick: `$XDG_STATE_HOME/oh-shell/wallpaper`.
    pub state_file: PathBuf,
    /// Bounded systemctl wait (tests shrink it to keep the suite fast).
    pub systemctl_timeout: Duration,
    /// Bounded matugen wait.
    pub matugen_timeout: Duration,
    /// How long a new swaybg must survive before it is trusted.
    pub ready_grace: Duration,
}

impl PickEnv {
    /// The production environment: binaries resolved off the ambient
    /// PATH (missing ones stay `None` and the flow degrades around
    /// them), the service the user's setup rotates with, and the state
    /// file under `$XDG_STATE_HOME` (XDG default `~/.local/state`).
    pub fn production() -> PickEnv {
        let path_var = path_env();
        let resolve = |name: &str| resolve_binary(name, &path_var);
        PickEnv {
            swaybg: resolve("swaybg"),
            systemctl: resolve("systemctl"),
            matugen: resolve("matugen"),
            service: ROTATE_SERVICE.to_string(),
            state_file: state_file_path(),
            systemctl_timeout: SYSTEMCTL_TIMEOUT,
            matugen_timeout: MATUGEN_TIMEOUT,
            ready_grace: READY_GRACE,
        }
    }
}

/// The pick state file: `$XDG_STATE_HOME/oh-shell/wallpaper`, XDG's
/// `~/.local/state` default when the variable is unset or empty.
fn state_file_path() -> PathBuf {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var_os("HOME").unwrap_or_default();
            PathBuf::from(home).join(".local/state")
        }
    };
    base.join("oh-shell/wallpaper")
}

/// What one pick (or startup pin) actually did — the wiring logs the
/// gaps and applies `theme` when present.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PickReport {
    /// The rotation service was ACTIVE and got stopped.
    pub stopped_service: bool,
    /// swaybg was spawned with the image (`-m fill`).
    pub drew: bool,
    /// The pick persisted under the state dir.
    pub persisted: bool,
    /// The derived palette, contrast-enforced and ready for the config
    /// writer.
    pub theme: Option<Vec<(String, String)>>,
    /// The palette reached the config file through the atomic writer (the
    /// event loop only reloads/refreshes; it never does this IO itself).
    pub theme_written: bool,
    /// The scheme the IMAGE chose (S20): `Some(true)` = dark scheme, `Some
    /// (false)` = light, `None` = no derivation ran (undecodable image or
    /// derive_theme off).
    pub scheme_dark: Option<bool>,
    /// Where the wall-clock went (S21): the pre-draw decode gate, the
    /// draw (spawn + grace + service stop + replace), and the theme
    /// derivation after the draw. Measured so the latency work has
    /// attributable numbers instead of a single opaque total.
    pub phases: PickPhases,
}

/// The pick flow's per-phase wall time (S21 evidence).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PickPhases {
    /// The one bounded decode that gates the flow (also the scheme-mode
    /// source).
    pub decode: Duration,
    /// swaybg spawn + readiness grace + the service stop + the replace.
    pub draw: Duration,
    /// The matugen run after the draw (never delays the wallpaper).
    pub theme: Duration,
}

/// The derived palette: the matugen color roles the mapping reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatugenColors {
    pub surface: String,
    pub on_surface: String,
    pub surface_container: String,
    pub surface_container_low: String,
    pub surface_container_high: String,
    pub surface_variant: String,
    pub on_surface_variant: String,
    pub outline: String,
    pub outline_variant: String,
    pub primary: String,
    pub on_primary: String,
    pub primary_container: String,
    pub on_primary_container: String,
    pub secondary_container: String,
    pub tertiary: String,
    pub error: String,
}

impl MatugenColors {
    /// Reads the REQUESTED scheme mode's section (`dark` or `light`);
    /// matugen always emits `default` alongside, so a role missing its
    /// mode falls back to it for robustness across versions.
    fn from_json(value: &serde_json::Value, dark: bool) -> Option<MatugenColors> {
        let colors = value.get("colors")?;
        let mode = if dark { "dark" } else { "light" };
        let read = |name: &str| -> Option<String> {
            let entry = colors.get(name)?;
            let section = entry.get(mode).or_else(|| entry.get("default"))?;
            let hex = section.get("color")?.as_str()?;
            Some(hex.to_string())
        };
        Some(MatugenColors {
            surface: read("surface")?,
            on_surface: read("on_surface")?,
            surface_container: read("surface_container")?,
            surface_container_low: read("surface_container_low")?,
            surface_container_high: read("surface_container_high")?,
            surface_variant: read("surface_variant")?,
            on_surface_variant: read("on_surface_variant")?,
            outline: read("outline")?,
            outline_variant: read("outline_variant")?,
            primary: read("primary")?,
            on_primary: read("on_primary")?,
            primary_container: read("primary_container")?,
            on_primary_container: read("on_primary_container")?,
            secondary_container: read("secondary_container")?,
            tertiary: read("tertiary")?,
            error: read("error")?,
        })
    }
}

/// Parses matugen 4.2's real JSON output (learned with a `--dry-run` on
/// a generated image under an isolated HOME): `colors.<name>.<mode>
/// .color`, with `mode` the scheme the image chose (S20). Garbage in,
/// `None` out — the caller keeps the theme.
pub fn parse_matugen_json(json: &str, dark: bool) -> Option<MatugenColors> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    MatugenColors::from_json(&value, dark)
}

/// Maps the matugen roles onto EVERY color token the desktop renderers
/// read (theme.rs's eight, plus the declared extras the rail, popouts,
/// dashboard and controls consume) — so no preset color stays stale.
///
/// S20: the mapping is mode-aware and perceptibility-first. A DARK image
/// gets the dark surface-container family (a tinted dark paper, not a
/// near-black default); a light image gets the tinted PRIMARY CONTAINER
/// as the paper — matugen's own light `surface` is near-white, which is
/// exactly why the user saw no background change. Whatever the mode, the
/// result goes through [`enforce_ink_contrast`]: every ink-on-its-surface
/// pair the renderers draw keeps WCAG 4.5:1, and only INK tokens adjust —
/// the image-derived surfaces (the whole point) are never rewritten.
pub fn map_theme_tokens(colors: &MatugenColors, dark: bool) -> Vec<(&'static str, String)> {
    let mut map: Vec<(&'static str, String)> = if dark {
        vec![
            ("bg", colors.surface_container.clone()),
            ("fg", colors.on_surface.clone()),
            ("accent", colors.primary.clone()),
            ("hover", colors.surface_container_high.clone()),
            ("card", colors.surface_container_high.clone()),
            ("muted", colors.on_surface_variant.clone()),
            ("on_accent", colors.on_primary.clone()),
            ("urgent", colors.error.clone()),
            ("pill", colors.surface_container_high.clone()),
            ("selected", colors.secondary_container.clone()),
            ("divider", colors.outline_variant.clone()),
            ("faint", colors.outline_variant.clone()),
            ("accent_deep", colors.on_primary_container.clone()),
            ("blush", colors.secondary_container.clone()),
            ("track", colors.secondary_container.clone()),
            ("umber", colors.outline.clone()),
            ("olive", colors.tertiary.clone()),
        ]
    } else {
        vec![
            // The perceived paper: the primary container is the light
            // family whose tint the eye actually reads (the plain light
            // surface is ~98% white and reads as "nothing changed").
            ("bg", colors.primary_container.clone()),
            ("fg", colors.on_primary_container.clone()),
            ("accent", colors.primary.clone()),
            ("hover", colors.surface_container_low.clone()),
            ("card", colors.surface_container.clone()),
            ("muted", colors.on_surface_variant.clone()),
            ("on_accent", colors.on_primary.clone()),
            ("urgent", colors.error.clone()),
            ("pill", colors.surface_container.clone()),
            ("selected", colors.secondary_container.clone()),
            ("divider", colors.outline_variant.clone()),
            ("faint", colors.outline_variant.clone()),
            ("accent_deep", colors.on_primary_container.clone()),
            ("blush", colors.secondary_container.clone()),
            ("track", colors.secondary_container.clone()),
            ("umber", colors.outline.clone()),
            ("olive", colors.tertiary.clone()),
        ]
    };
    enforce_ink_contrast(&mut map);
    map
}

/// The ink-on-its-surface pairs the renderers actually draw (text AND
/// icon glyphs): the rail/dashboard/panel inks on the paper, ink on the
/// raised chips (card/hover/pill/selected), and content on accent fills.
/// Decorative fills and rules (divider, track, blush, umber, card
/// itself) carry no glyphs and stay as the palette derived them.
const CONTRAST_PAIRS: &[(&str, &str)] = &[
    ("fg", "bg"),
    ("muted", "bg"),
    ("accent", "bg"),
    ("accent_deep", "bg"),
    ("urgent", "bg"),
    ("olive", "bg"),
    ("faint", "bg"),
    ("fg", "card"),
    ("muted", "card"),
    ("fg", "hover"),
    ("fg", "pill"),
    ("fg", "selected"),
    ("on_accent", "accent"),
];

/// The minimum WCAG 2.x contrast the shell guarantees for text and icons
/// on every derived surface (the user's own number).
const MIN_CONTRAST: f64 = 4.5;

/// One sRGB channel byte through WCAG's linearization.
fn contrast_channel(digits: u8) -> f64 {
    let c = f64::from(digits) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.x relative luminance of a `#rrggbb` color (alpha ignored: the
/// derived palettes are opaque).
fn relative_luminance(hex: &str) -> f64 {
    let digits = hex.strip_prefix('#').unwrap_or(hex);
    let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0);
    0.2126 * contrast_channel(byte(0))
        + 0.7152 * contrast_channel(byte(2))
        + 0.0722 * contrast_channel(byte(4))
}

/// The WCAG contrast ratio of two `#rrggbb` colors.
fn contrast_ratio_hex(a: &str, b: &str) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = (la.max(lb), la.min(lb));
    (hi + 0.05) / (lo + 0.05)
}

/// Formats an opaque `#rrggbb` color from channel bytes.
fn hex_bytes(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Parses `#rrggbb` (or `#rgb`) into channel bytes; garbage → gray.
fn hex_to_bytes(hex: &str) -> (u8, u8, u8) {
    let digits = hex.strip_prefix('#').unwrap_or(hex);
    if digits.len() == 6 {
        let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0);
        (byte(0), byte(2), byte(4))
    } else if digits.len() == 3 {
        let byte = |i: usize| {
            let doubled = format!("{}{}", &digits[i..i + 1], &digits[i..i + 1]);
            u8::from_str_radix(&doubled, 16).unwrap_or(0)
        };
        (byte(0), byte(1), byte(2))
    } else {
        (0, 0, 0)
    }
}

/// Blends an opaque color toward `#ffffff` (`t` = 1.0) or `#000000`
/// (`t` < 0) linearly in sRGB channels, keeping its hue proportions.
fn blend_to_extreme(hex: &str, t: f64) -> String {
    let (r, g, b) = hex_to_bytes(hex);
    let mix = |channel: u8| -> u8 {
        let target = if t >= 0.0 { 255.0 } else { 0.0 };
        let t = t.clamp(-1.0, 1.0).abs();
        (f64::from(channel) + (target - f64::from(channel)) * t).round().clamp(0.0, 255.0) as u8
    };
    hex_bytes(mix(r), mix(g), mix(b))
}

/// Adjusts ONE ink color until it reaches [`MIN_CONTRAST`] against its
/// surface: the ink steps toward whichever extreme (white or black) the
/// surface admits with the larger ratio, keeping as much of its hue as
/// the minimum allows. The surface is NEVER touched — the wallpaper's
/// colour stays. An ink that already passes comes back byte-identical.
fn adjust_ink_to_contrast(ink: &str, surface: &str) -> String {
    if contrast_ratio_hex(ink, surface) >= MIN_CONTRAST {
        return ink.to_string();
    }
    let toward_white = blend_to_extreme(ink, 1.0);
    let toward_black = blend_to_extreme(ink, -1.0);
    let white_ratio = contrast_ratio_hex(&toward_white, surface);
    let black_ratio = contrast_ratio_hex(&toward_black, surface);
    let direction = if white_ratio >= black_ratio { 1.0 } else { -1.0 };
    // Ten steps is far past where 4.5:1 is always reachable (the extreme
    // itself always is: a surface admits one side at >= 4.68 unless its
    // luminance sits in the narrow mid band where BOTH sides pass).
    for step in 1..=10 {
        let candidate = blend_to_extreme(ink, direction * f64::from(step) / 10.0);
        if contrast_ratio_hex(&candidate, surface) >= MIN_CONTRAST {
            return candidate;
        }
    }
    if direction > 0.0 { toward_white } else { toward_black }
}

/// Enforces the shell's contrast contract on a token map IN PLACE: every
/// pair in [`CONTRAST_PAIRS`] ends at >= [`MIN_CONTRAST`], surfaces byte-
/// identical. Runs on every derived palette before it reaches the config
/// (S20: "en el texto e iconos esté su contraste para que se pueda ver
/// mejor"), so no renderer can receive an unreadable pair.
fn enforce_ink_contrast(tokens: &mut [(&'static str, String)]) {
    for (ink, surface) in CONTRAST_PAIRS {
        let (Some(ink_value), Some(surface_value)) = (
            tokens.iter().find(|(name, _)| name == ink),
            tokens.iter().find(|(name, _)| name == surface),
        ) else {
            continue;
        };
        let ink_hex = ink_value.1.clone();
        let surface_hex = surface_value.1.clone();
        if let Some(slot) = tokens.iter_mut().find(|(name, _)| name == ink) {
            slot.1 = adjust_ink_to_contrast(&ink_hex, &surface_hex);
        }
    }
}

/// The scheme decision (S20): the already-decoded thumbnail's mean WCAG
/// luminance decides — dark image → dark scheme, light image → light.
/// Alpha-transparent pixels are skipped; an all-transparent image reads
/// as luminance 0 (dark), which is as honest as "no colour" gets.
pub fn image_prefers_dark(pixmap: &tiny_skia::Pixmap) -> bool {
    let pixels = pixmap.pixels();
    if pixels.is_empty() {
        return true;
    }
    // Bounded sampling: at most ~4096 spread points decide, which keeps
    // the cost negligible on any thumbnail and the result stable.
    let stride = pixels.len().div_ceil(4096).max(1);
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for pixel in pixels.iter().step_by(stride) {
        let (r, g, b, a) = (
            pixel.red(),
            pixel.green(),
            pixel.blue(),
            pixel.alpha(),
        );
        if a == 0 {
            continue;
        }
        // Un-premultiply so a translucent pixel counts by its real colour.
        let demultiply = |channel: u8| -> u8 {
            ((u16::from(channel) * 255 + u16::from(a) / 2) / u16::from(a)).min(255) as u8
        };
        let (r, g, b) = (demultiply(r), demultiply(g), demultiply(b));
        sum += 0.2126 * contrast_channel(r) + 0.7152 * contrast_channel(g) + 0.0722 * contrast_channel(b);
        count += 1;
    }
    if count == 0 {
        return true;
    }
    (sum / f64::from(count as u32)) < 0.5
}

/// Waits for a child with a deadline: `Some(status)` when it exited,
/// `None` when the deadline killed it (or the wait failed). Every external
/// process in this module goes through here, so none can hang the worker.
fn wait_bounded(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// Runs one already-built command with nulled stdio and a bounded wait.
fn run_bounded(mut command: Command, timeout: Duration) -> Option<ExitStatus> {
    let mut child = command.spawn().ok()?;
    wait_bounded(&mut child, timeout)
}

/// One drain pass's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drain {
    /// The pipe is open (or has data later): the caller polls again.
    Open,
    /// The pipe is closed: no more output can arrive.
    Eof,
    /// The overall deadline passed while output kept coming.
    Deadline,
}

/// Drains whatever the pipe holds right now, appending at most
/// [`MATUGEN_OUTPUT_MAX`] bytes (the rest is discarded, never buffered).
/// `WouldBlock` ends one pass; the returned flag is `true` on EOF (the pipe
/// is closed, no more output can arrive). The deadline is checked between
/// reads, so a writer that never goes quiet still cannot keep this loop
/// alive past it.
fn drain_capped(
    pipe: &mut impl std::io::Read,
    kept: &mut Vec<u8>,
    deadline: Instant,
) -> std::io::Result<Drain> {
    let mut chunk = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            return Ok(Drain::Deadline);
        }
        match pipe.read(&mut chunk) {
            Ok(0) => return Ok(Drain::Eof),
            Ok(read) => {
                let room = MATUGEN_OUTPUT_MAX as usize - kept.len();
                kept.extend_from_slice(&chunk[..read.min(room)]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(Drain::Open),
            Err(err) => return Err(err),
        }
    }
}

/// Runs matugen bounded, with NO detached reader: the worker drains the
/// non-blocking pipe itself while polling the child against one deadline
/// (so the child never blocks on a full pipe). Once the child exits, all of
/// its output is already in the pipe: one last drain reads it and an
/// inherited writer (a grandchild holding the pipe) only delays EOF, which
/// is never waited for. `None` on a timeout or a failed run — the caller
/// keeps the current theme and logs. `dark` picks the scheme mode (S20):
/// the image's own luminance decides, not a hardcoded `-m light`.
fn run_matugen(matugen: &Path, image: &Path, dark: bool, timeout: Duration) -> Option<MatugenColors> {
    let mut child = Command::new(matugen)
        .args([
            "image",
            "--dry-run",
            "--prefer",
            "lightness",
            "-j",
            "hex",
            "-m",
            if dark { "dark" } else { "light" },
        ])
        .arg(image)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let deadline = Instant::now() + timeout;
    let mut kept: Vec<u8> = Vec::new();
    loop {
        match drain_capped(&mut pipe, &mut kept, deadline) {
            Ok(Drain::Open) => {}
            Ok(Drain::Eof) => {
                // The pipe closed early: no more output can arrive, so wait
                // for the child within the same deadline instead of polling a
                // hung-up fd in a spin.
                let remaining = deadline.saturating_duration_since(Instant::now());
                return wait_bounded(&mut child, remaining)
                    .filter(|status| status.success())
                    .and_then(|_| parse_matugen_json(&String::from_utf8_lossy(&kept), dark));
            }
            Ok(Drain::Deadline) => break,
            Err(_) => break,
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // The child is gone: its writes are complete. Drain once more
                // and return, never waiting for an inherited writer's EOF.
                let _ = drain_capped(&mut pipe, &mut kept, deadline);
                if !status.success() {
                    return None;
                }
                let stdout = String::from_utf8_lossy(&kept);
                return parse_matugen_json(&stdout, dark);
            }
            Ok(None) => {}
            Err(_) => break,
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline - now;
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // Short slices: an inherited writer keeps the pipe open with no data,
        // so the child's exit must be re-checked often, not only after the
        // whole deadline.
        let millis = remaining.as_millis().clamp(1, 50) as i32;
        let polled = unsafe { libc::poll(&mut poll_fd, 1, millis) };
        if polled < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// One bounded systemctl call (argument array, nulled stdio).
fn systemctl(
    systemctl: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<ExitStatus> {
    let mut command = Command::new(systemctl);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run_bounded(command, timeout)
}

/// Stops the user's rotation service IF it is active. Never disables,
/// never edits the unit or its script; a missing systemctl just logs.
fn stop_service_if_active(systemctl: &Path, service: &str, timeout: Duration) -> bool {
    match self::systemctl(systemctl, &["--user", "is-active", "--quiet", service], timeout) {
        Some(status) if status.success() => {
            match self::systemctl(systemctl, &["--user", "stop", service], timeout) {
                Some(status) if status.success() => true,
                Some(status) => {
                    eprintln!(
                        "oh-shell wallpaper: systemctl stop {service} failed ({status}); rotation may continue"
                    );
                    false
                }
                None => {
                    eprintln!(
                        "oh-shell wallpaper: systemctl stop {service} timed out; rotation may continue"
                    );
                    false
                }
            }
        }
        Some(_) => false, // inactive or failed query — nothing to stop
        None => {
            eprintln!(
                "oh-shell wallpaper: systemctl unavailable; the rotation service is left as it is"
            );
            false
        }
    }
}

/// Starts the rotation service again when a pick had to stop it and the
/// draw then failed (the rollback half of the never-leave-the-user rule).
fn start_service(systemctl: &Path, service: &str, timeout: Duration) -> bool {
    matches!(
        self::systemctl(systemctl, &["--user", "start", service], timeout),
        Some(status) if status.success()
    )
}

/// Whether `path` is a regular, executable file (an `is_file`-only check
/// would happily "draw" with a non-executable path).
fn executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Spawns swaybg with nulled stdio and an exit-with-parent tie: when
/// oh-shell dies (even by SIGKILL) the compositor's wallpaper process gets
/// SIGTERM, so restarts never accumulate orphans. The child is checked
/// against the already-dead-parent race right after the fork.
fn parent_still_alive(recorded: libc::pid_t, current: libc::pid_t) -> bool {
    recorded == current
}

fn spawn_swaybg(swaybg: &Path, image: &Path) -> std::io::Result<Child> {
    // The pid the forked child will see as its parent: our own.
    let parent = std::process::id() as libc::pid_t;
    let mut command = Command::new(swaybg);
    command
        .args(["-m", "fill", "-i"])
        .arg(image)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: pre_exec runs between fork and exec; prctl/getppid/_exit are
    // async-signal-safe and touch no Rust state.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent may already be gone before prctl ran: compare with
            // the pid recorded before the fork (never with init's 1, which
            // is also a legitimate parent pid).
            if !parent_still_alive(parent, libc::getppid()) {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Spawns swaybg and confirms it SURVIVES the readiness grace: only a
/// process that is still alive (a real wallpaper) is trusted. A crash on
/// start is killed, reaped and reported as a failed draw.
fn spawn_ready_swaybg(
    swaybg: &Path,
    image: &Path,
    grace: Duration,
) -> std::io::Result<Child> {
    let mut child = spawn_swaybg(swaybg, image)?;
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = child.wait();
                return Err(std::io::Error::other(format!(
                    "swaybg exited before drawing ({status})"
                )));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Ok(child);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
    }
}

/// Replaces ONLY the swaybg processes oh-shell itself started, and only
/// after the replacement is confirmed ALIVE at the moment of destruction:
/// the tracked children are killed and reaped under the same lock that just
/// checked the new child, and a swaybg started elsewhere is never touched.
/// A dead replacement is reaped and reported (`false`): nothing was
/// destroyed, so the caller can roll the rotation service back. The new
/// child stays tracked so the NEXT pick replaces exactly it; dropping the
/// handle elsewhere never kills it.
fn replace_own_swaybg_if_alive(own: &Mutex<Vec<Child>>, mut child: Child) -> bool {
    let mut own = own.lock().expect("wallpaper swaybg tracker");
    match child.try_wait() {
        Ok(None) => {}
        _ => {
            // Exited (or unwaitable) between the grace and now: reap it and
            // keep every previous wallpaper running.
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
    }
    for mut previous in own.drain(..) {
        let _ = previous.kill();
        let _ = previous.wait();
    }
    own.push(child);
    true
}

/// Persists the picked image path so the pin survives a reboot. Raw OS
/// bytes (a path is not UTF-8) in an atomically replaced file: a crash
/// mid-write can never leave a truncated pick behind.
pub fn persist_pick(env: &PickEnv, image: &Path) -> bool {
    if let Some(parent) = env.state_file.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("oh-shell wallpaper: cannot create the state dir: {err}");
            return false;
        }
    }
    let mut bytes = image.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    match crate::settings::write_atomic(&env.state_file, &bytes) {
        Ok(()) => true,
        Err(err) => {
            eprintln!("oh-shell wallpaper: cannot persist the pick: {err}");
            false
        }
    }
}

/// Reads the persisted pick, if any. Blank or missing → `None`.
pub fn load_persisted_pick(env: &PickEnv) -> Option<PathBuf> {
    let bytes = std::fs::read(&env.state_file).ok()?;
    if let Some(end) = bytes.iter().position(|byte| *byte == 0) {
        if end == 0 {
            return None;
        }
        return Some(PathBuf::from(std::ffi::OsString::from_vec(bytes[..end].to_vec())));
    }
    // Legacy newline form: strip the line ending, keep the rest verbatim.
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map(|index| index + 1)
        .unwrap_or(0);
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes[..end].to_vec())))
}

/// The pick flow (L4), in the one order that never leaves the user without
/// a wallpaper: the image must exist AND decode, swaybg must be executable,
/// the replacement must start and SURVIVE its grace, and only then is the
/// rotation service stopped and the previous swaybg replaced. A failed draw
/// restarts a service it had stopped, and the pick is persisted only after
/// the draw succeeded. Every gap degrades with a log and no crash.
pub fn apply_pick(
    image: &Path,
    env: &PickEnv,
    own_swaybg: &Mutex<Vec<Child>>,
    derive_theme: bool,
) -> PickReport {
    let mut report = PickReport::default();
    let image = absolute_path(image);
    if !image.is_file() {
        eprintln!(
            "oh-shell wallpaper: the picked image is gone ({}) — nothing drawn, rotation untouched",
            image.display()
        );
        return report;
    }
    // ONE bounded decode gates the flow AND decides the scheme (S20):
    // the thumbnail's mean luminance picks dark or light matugen, so no
    // second full decode is spent on the decision.
    let decode_start = Instant::now();
    let decoded = decode_thumbnail_file(&image);
    report.phases.decode = decode_start.elapsed();
    let pixmap = match decoded {
        Ok(pixmap) => pixmap,
        Err(_) => {
            eprintln!(
                "oh-shell wallpaper: the picked image does not decode ({}) — nothing drawn, rotation untouched",
                image.display()
            );
            return report;
        }
    };
    let dark = image_prefers_dark(&pixmap);
    report.scheme_dark = Some(dark);
    drop(pixmap);
    let swaybg = match env.swaybg.as_ref().filter(|path| executable_file(path)) {
        Some(path) => path.clone(),
        None => {
            eprintln!(
                "oh-shell wallpaper: swaybg unavailable or not executable — nothing drawn, rotation untouched"
            );
            return report;
        }
    };
    // Start the replacement and prove it survives BEFORE touching the
    // service or the previous wallpaper.
    let draw_start = Instant::now();
    let child = match spawn_ready_swaybg(&swaybg, &image, env.ready_grace) {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "oh-shell wallpaper: swaybg failed to start ({err}) — the previous wallpaper and the rotation stay"
            );
            return report;
        }
    };
    // Now (and only now) the rotation can be stopped: the pick is drawn.
    let mut stopped = false;
    if let Some(systemctl) = env.systemctl.as_ref() {
        stopped = stop_service_if_active(systemctl, &env.service, env.systemctl_timeout);
        report.stopped_service = stopped;
    } else {
        eprintln!(
            "oh-shell wallpaper: systemctl unavailable — the rotation service is left as it is"
        );
    }
    // Re-check the replacement after the stop and immediately before the
    // previous wallpaper is destroyed: only a live process may replace it.
    if !replace_own_swaybg_if_alive(own_swaybg, child) {
        eprintln!(
            "oh-shell wallpaper: the replacement died before the previous wallpaper was replaced"
        );
        // Every failure after the stop restores the rotation it stopped.
        if stopped {
            let systemctl = env.systemctl.as_ref().expect("stopped implies systemctl");
            if start_service(systemctl, &env.service, env.systemctl_timeout) {
                report.stopped_service = false;
            } else {
                eprintln!(
                    "oh-shell wallpaper: could not restart {}; rotation stays stopped",
                    env.service
                );
            }
        }
        return report;
    }
    report.drew = true;
    report.phases.draw = draw_start.elapsed();
    // Persisted only after the replacement is drawn.
    report.persisted = persist_pick(env, &image);
    if derive_theme {
        // The theme runs AFTER the draw and never delays the wallpaper
        // (S21): its seconds are the palette's, not the image's.
        let theme_start = Instant::now();
        match env.matugen.as_ref() {
            Some(matugen) => match run_matugen(matugen, &image, dark, env.matugen_timeout) {
                Some(colors) => {
                    report.theme = Some(
                        map_theme_tokens(&colors, dark)
                            .into_iter()
                            .map(|(k, v)| (k.to_string(), v))
                            .collect(),
                    );
                }
                None => eprintln!(
                    "oh-shell wallpaper: matugen failed — the wallpaper applies, the theme stays"
                ),
            },
            None => eprintln!(
                "oh-shell wallpaper: matugen unavailable — the wallpaper applies, the theme stays"
            ),
        }
        report.phases.theme = theme_start.elapsed();
    }
    report
}

/// The startup pin: a persisted pick re-applies the same way (stop the
/// active rotation, draw) so it survives a reboot. No state, gone image,
/// missing swaybg — nothing happens, the rotation keeps going. It runs as a
/// worker task, serialized with user picks, so a pin can never overwrite a
/// newer pick.
pub fn startup_pin(env: &PickEnv, own_swaybg: &Mutex<Vec<Child>>) -> PickReport {
    let Some(persisted) = load_persisted_pick(env) else {
        return PickReport::default();
    };
    let mut report = apply_pick(&persisted, env, own_swaybg, false);
    // The state file is already there; a re-write only churns the mtime.
    report.persisted = false;
    report
}

// ---------------------------------------------------------------------------
// The worker (one thread; scans, thumbnails and picks off the event loop)
// ---------------------------------------------------------------------------

/// One worker result, delivered on the shell's event channel.
#[derive(Debug)]
pub enum WallpaperEvent {
    /// The folder listing (bounded).
    Scanned { dir: PathBuf, paths: Vec<PathBuf> },
    /// One decoded thumbnail; `None` = undecodable (the placeholder).
    Thumb { path: PathBuf, thumb: Option<Arc<tiny_skia::Pixmap>> },
    /// The pick flow finished; the wiring applies `report.theme`.
    Picked(PickReport),
    /// The derived theme was written AND evaluated on the worker: the event
    /// loop applies this config directly (no file IO on the loop) only while
    /// `generation` still owns the theme intent.
    ThemeApplied {
        generation: u64,
        config: Box<crate::render::BarConfig>,
    },
}

/// The config write one pick may own: the file, plus the intent
/// generation it was requested under. A newer pick or a manual theme
/// change bumps the shared generation, so a late matugen can never
/// overwrite the newer intent.
#[derive(Clone, Debug)]
pub struct ThemeWrite {
    pub generation: u64,
    pub config_file: PathBuf,
}

/// One queued job. `origin` is the requesting frame's index: cancellation is
/// per frame, so closing one monitor's launcher never drops another's scan or
/// thumbnails.
#[derive(Debug)]
pub enum WallpaperTask {
    Scan { dir: PathBuf, origin: usize },
    Thumb { path: PathBuf, origin: usize },
    Pick {
        path: PathBuf,
        derive_theme: bool,
        theme: Option<ThemeWrite>,
    },
    /// Re-apply the persisted pick at startup. Queued on the same worker as
    /// user picks, so the restore and a pick are one serialized pipeline and
    /// the newest intent wins.
    Pin,
}

/// State shared between the worker handle and its one thread.
struct WorkerState {
    queue: std::collections::VecDeque<WallpaperTask>,
    /// (origin, path) already queued or in flight as thumbs (dedupe: a fast
    /// keyboard walk must not pile decodes of the same image; per origin so
    /// two carousels can each get their own event).
    pending_thumbs: std::collections::HashSet<(usize, PathBuf)>,
    shutdown: bool,
}

/// The wallpaper worker: ONE thread, previews FIFO, picks and pins
/// jumping ahead of them (S21), thumb dedupe. Created
/// with the production [`PickEnv`]; dropping the handle stops the
/// thread (queued work dies with it — a closed drawer's requests are
/// exactly the memory that must return).
pub struct WallpaperWorker {
    env: PickEnv,
    own_swaybg: Arc<Mutex<Vec<Child>>>,
    state: Arc<Mutex<WorkerState>>,
    signal: Arc<Condvar>,
    /// The newest theme intent. A pick captures it; a manual theme change or
    /// a newer pick bumps it. Shared with the event loop.
    intent: Arc<AtomicU64>,
}

impl WallpaperWorker {
    /// Wires the worker to the shell's event channel. Production picks
    /// up the ambient binaries; tests pass their fakes through `env`.
    /// The sink is any `Fn(WallpaperEvent) -> bool` (`true` = delivered),
    /// so the worker rides the event loop's own channel type without
    /// this module depending on it.
    pub fn new<S>(events: S, env: PickEnv) -> WallpaperWorker
    where
        S: Fn(WallpaperEvent) -> bool + Send + 'static,
    {
        let worker = WallpaperWorker {
            env,
            own_swaybg: Arc::new(Mutex::new(Vec::new())),
            state: Arc::new(Mutex::new(WorkerState {
                queue: std::collections::VecDeque::new(),
                pending_thumbs: std::collections::HashSet::new(),
                shutdown: false,
            })),
            signal: Arc::new(Condvar::new()),
            intent: Arc::new(AtomicU64::new(0)),
        };
        worker.spawn(events);
        worker
    }

    fn spawn<S>(&self, events: S)
    where
        S: Fn(WallpaperEvent) -> bool + Send + 'static,
    {
        let env = self.env.clone();
        let own = self.own_swaybg.clone();
        let state = self.state.clone();
        let signal = self.signal.clone();
        let intent = self.intent.clone();
        std::thread::Builder::new()
            .name("oh-shell-wallpaper".into())
            .spawn(move || worker_loop(env, own, state, signal, intent, events))
            .expect("spawn the wallpaper worker");
    }

    /// The shared tracker of the swaybg processes oh-shell itself
    /// started. The startup pin uses it so a later pick replaces exactly
    /// the processes this shell drew — never a foreign one.
    #[allow(dead_code)] // the shared tracker handle, used by tests and future wiring
    pub fn own_swaybg_handle(&self) -> Arc<Mutex<Vec<Child>>> {
        self.own_swaybg.clone()
    }

    /// The shared theme-intent generation (see [`ThemeWrite`]).
    pub fn intent_handle(&self) -> Arc<AtomicU64> {
        self.intent.clone()
    }

    /// Queues one job — never blocks. Thumb dedupe: a path already
    /// queued or in flight for the same origin is skipped (its event is
    /// coming). See [`enqueue_task`] for the ordering contract.
    pub fn request(&self, task: WallpaperTask) {
        let mut state = self.state.lock().expect("wallpaper worker state");
        if state.shutdown {
            return;
        }
        let WorkerState { queue, pending_thumbs, .. } = &mut *state;
        enqueue_task(queue, pending_thumbs, task);
        self.signal.notify_one();
    }

    /// Drops the queued PREVIEW jobs of ONE frame (its drawer closed; idle
    /// memory rule) while keeping queued picks and every other frame's work:
    /// a scan or decode another monitor still needs is never canceled by a
    /// sibling closing. The in-flight job finishes and delivers — dropping
    /// it mid-decode cannot race the event consumer anyway.
    pub fn cancel_previews(&self, origin: usize) {
        let mut state = self.state.lock().expect("wallpaper worker state");
        let WorkerState { queue, pending_thumbs, .. } = &mut *state;
        retain_previews_for_others(queue, pending_thumbs, origin);
    }

    /// Drops one removed frame's queued previews and rebases every later
    /// frame's origins (queue and dedupe set) instead of cancelling and
    /// re-requesting them: no request mark is left pointing at shifted work.
    pub fn rebase_previews(&self, removed: usize) {
        let mut state = self.state.lock().expect("wallpaper worker state");
        let WorkerState { queue, pending_thumbs, .. } = &mut *state;
        rebase_preview_origins(queue, pending_thumbs, removed);
    }
}

/// Queues one job (S21's ordering contract, pure so tests pin it):
///
/// - **Thumbs** keep the dedupe set and run FIFO (a fast keyboard walk
///   must not pile decodes of the same image).
/// - **Picks and pins jump ahead of every queued preview** — scan and
///   thumbs — landing right behind the ONE in-flight job, so a pick can
///   never queue behind a carousel burst of decodes (S21's >5 s report).
///   Among themselves they stay FIFO: the newest pick draws last, and the
///   theme-intent generation already gives the newest pick the config.
/// - **Scans** stay FIFO behind previews.
fn enqueue_task(
    queue: &mut std::collections::VecDeque<WallpaperTask>,
    pending: &mut std::collections::HashSet<(usize, PathBuf)>,
    task: WallpaperTask,
) {
    match task {
        WallpaperTask::Thumb { path, origin } => {
            if pending.insert((origin, path.clone())) {
                queue.push_back(WallpaperTask::Thumb { path, origin });
            }
        }
        WallpaperTask::Pick { .. } | WallpaperTask::Pin => {
            let position = queue
                .iter()
                .position(|queued| {
                    !matches!(queued, WallpaperTask::Pick { .. } | WallpaperTask::Pin)
                })
                .unwrap_or(queue.len());
            queue.insert(position, task);
        }
        other => queue.push_back(other),
    }
}

/// Keeps every queued job except one frame's previews: another monitor's
/// scan/decodes and every pick (or pin) survive its sibling closing.
fn retain_previews_for_others(
    queue: &mut std::collections::VecDeque<WallpaperTask>,
    pending: &mut std::collections::HashSet<(usize, PathBuf)>,
    origin: usize,
) {
    queue.retain(|task| match task {
        WallpaperTask::Scan { origin: task_origin, .. }
        | WallpaperTask::Thumb { origin: task_origin, .. } => *task_origin != origin,
        WallpaperTask::Pick { .. } | WallpaperTask::Pin => true,
    });
    pending.retain(|(task_origin, _)| *task_origin != origin);
}

/// Rebases the per-frame origins after frame `removed` leaves the list: its
/// queued previews are dropped and every later origin shifts down by one, in
/// the queue AND in the dedupe set. The surviving frames keep their request
/// marks (their work was rebased, not cancelled), so no stale mark can starve
/// a re-request.
fn rebase_preview_origins(
    queue: &mut std::collections::VecDeque<WallpaperTask>,
    pending: &mut std::collections::HashSet<(usize, PathBuf)>,
    removed: usize,
) {
    fn rebase(origin: usize, removed: usize) -> Option<usize> {
        match origin.cmp(&removed) {
            std::cmp::Ordering::Less => Some(origin),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(origin - 1),
        }
    }
    let mut rebuilt = std::collections::VecDeque::with_capacity(queue.len());
    for task in queue.drain(..) {
        match task {
            WallpaperTask::Scan { dir, origin } => {
                if let Some(origin) = rebase(origin, removed) {
                    rebuilt.push_back(WallpaperTask::Scan { dir, origin });
                }
            }
            WallpaperTask::Thumb { path, origin } => {
                if let Some(origin) = rebase(origin, removed) {
                    rebuilt.push_back(WallpaperTask::Thumb { path, origin });
                }
            }
            other => rebuilt.push_back(other),
        }
    }
    *queue = rebuilt;
    *pending = pending
        .drain()
        .filter_map(|(origin, path)| rebase(origin, removed).map(|origin| (origin, path)))
        .collect();
}

impl Drop for WallpaperWorker {
    fn drop(&mut self) {
        let mut state = self.state.lock().expect("wallpaper worker state");
        state.shutdown = true;
        state.queue.clear();
        state.pending_thumbs.clear();
        self.signal.notify_one();
    }
}

/// Applies a derived palette to the config through the shared atomic writer:
/// the candidate is evaluated first, the file is replaced by rename, and the
/// `current` check runs again just before the rename so a manual theme change
/// made meanwhile wins. Runs on the worker, never the event loop.
fn write_theme_palette(
    config_file: &Path,
    palette: &[(String, String)],
    current: impl FnMut() -> bool,
) -> Option<crate::render::BarConfig> {
    // The validator is also the producer: the fully evaluated candidate it
    // accepts is exactly what the event loop applies, so the loop never
    // reads the file again.
    let mut evaluated = None;
    let outcome = crate::settings::write_config_file(
        config_file,
        |text| {
            crate::settings::apply_wallpaper_theme(text, palette)
                .map_err(|err| err.to_string())
        },
        |candidate| match crate::theme::evaluate_bar_config(candidate) {
            Ok(config) => {
                evaluated = Some(config);
                Ok(())
            }
            Err(err) => Err(err),
        },
        current,
    );
    match outcome {
        Ok(_) => evaluated,
        Err(err) => {
            eprintln!("oh-shell wallpaper: the derived theme was not written: {err}");
            None
        }
    }
}

fn worker_loop<S>(
    env: PickEnv,
    own: Arc<Mutex<Vec<Child>>>,
    state: Arc<Mutex<WorkerState>>,
    signal: Arc<Condvar>,
    intent: Arc<AtomicU64>,
    events: S,
) where
    S: Fn(WallpaperEvent) -> bool,
{
    loop {
        let task = {
            let mut guard = state.lock().expect("wallpaper worker state");
            loop {
                if guard.shutdown {
                    return;
                }
                match guard.queue.pop_front() {
                    Some(task) => {
                        if let WallpaperTask::Thumb { path, origin } = &task {
                            guard.pending_thumbs.remove(&(*origin, path.clone()));
                        }
                        break task;
                    }
                    None => {
                        guard = signal.wait(guard).expect("wallpaper worker wait");
                    }
                }
            }
        };
        match task {
            WallpaperTask::Scan { dir, .. } => {
                let paths = scan_wallpaper_dir(&dir);
                if !events(WallpaperEvent::Scanned { dir, paths }) {
                    return;
                }
            }
            WallpaperTask::Thumb { path, .. } => {
                let thumb = decode_thumbnail_file(&path).ok().map(Arc::new);
                if !events(WallpaperEvent::Thumb { path, thumb }) {
                    return;
                }
            }
            WallpaperTask::Pin => {
                // The restore is serialized with user picks on this thread;
                // nothing to report (the theme is already in the config).
                let _ = startup_pin(&env, &own);
            }
            WallpaperTask::Pick { path, derive_theme, theme } => {
                let mut report = apply_pick(&path, &env, &own, derive_theme);
                let mut applied = None;
                if let Some(write) = theme {
                    match report.theme.as_ref() {
                        Some(palette) if intent.load(Ordering::SeqCst) == write.generation => {
                            let current = intent.clone();
                            let generation = write.generation;
                            applied = write_theme_palette(
                                &write.config_file,
                                palette,
                                move || current.load(Ordering::SeqCst) == generation,
                            )
                            .map(|config| (generation, config));
                            report.theme_written = applied.is_some();
                        }
                        Some(_) => eprintln!(
                            "oh-shell wallpaper: a newer theme intent arrived; keeping it"
                        ),
                        None => {}
                    }
                }
                if !events(WallpaperEvent::Picked(report)) {
                    return;
                }
                if let Some((generation, config)) = applied {
                    if !events(WallpaperEvent::ThemeApplied {
                        generation,
                        config: Box::new(config),
                    }) {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    // -----------------------------------------------------------------
    // Fake executables: every test drives the flow through shell scripts
    // in its own temp dir — never the real systemctl/swaybg/matugen.
    // -----------------------------------------------------------------

    /// One fake binary: `name` inside a fresh temp dir, `body` its shell
    /// script. A logging script appends its argv to the test's log file
    /// (baked into the script — no ambient env, no cross-test races), so
    /// a test can assert exactly what the flow invoked.
    struct FakeBin {
        path: PathBuf,
        dir: PathBuf,
    }

    impl FakeBin {
        fn new(name: &str, body: &str) -> FakeBin {
            let dir = std::env::temp_dir().join(format!(
                "oh-f16-fake-{}-{}-{:?}",
                name,
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).expect("fake bin dir");
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("fake bin script");
            make_executable(&path);
            FakeBin { path, dir }
        }

        /// A fake that appends its argv to `log`, then runs `body`.
        fn logging(name: &str, log: &Path, body: &str) -> FakeBin {
            let quoted = log.display().to_string().replace('\'', "");
            Self::new(
                name,
                &format!("printf '%s\\n' \"$*\" >> '{quoted}'\n{body}"),
            )
        }

        /// A fake that prints `stdout` then exits 0.
        fn printing(name: &str, stdout: &Path) -> FakeBin {
            Self::new(
                name,
                &format!("cat '{}'\n", stdout.display().to_string().replace('\'', "")),
            )
        }
    }

    impl Drop for FakeBin {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).expect("script exists").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod");
    }

    /// A log file a fake binary appends to.
    struct FakeLog(PathBuf);

    impl FakeLog {
        fn new(dir: &Path) -> FakeLog {
            let path = dir.join("fake.log");
            std::fs::create_dir_all(dir).expect("log dir");
            FakeLog(path)
        }

        fn lines(&self) -> Vec<String> {
            std::fs::read_to_string(&self.0)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oh-f16-wall-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A tiny real PNG on disk (valid bytes, decodable).
    fn tiny_png_file(dir: &Path, name: &str) -> PathBuf {
        let mut pixmap = tiny_skia::Pixmap::new(64, 36).expect("pixmap");
        for (index, pixel) in pixmap.pixels_mut().iter_mut().enumerate() {
            let tone = (index % 255) as u8;
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(tone, 128, 64, 255)
                .expect("opaque");
        }
        let path = dir.join(name);
        std::fs::write(&path, pixmap.encode_png().expect("encode")).expect("write");
        path
    }

    /// A matugen JSON fixture: the REAL output shape, captured from
    /// `matugen image --dry-run --prefer lightness -j hex` on a
    /// generated image (the probe run, only the keys the parser reads;
    /// both modes so either scheme decision can parse it).
    const MATUGEN_JSON: &str = r##"{
  "colors": {
    "surface":                  { "dark": { "color": "#1a110e" }, "default": { "color": "#fff8f6" }, "light": { "color": "#fff8f6" } },
    "on_surface":               { "dark": { "color": "#f1dfd9" }, "default": { "color": "#231a16" }, "light": { "color": "#231a16" } },
    "surface_container":        { "dark": { "color": "#271e1a" }, "default": { "color": "#fceae4" }, "light": { "color": "#fceae4" } },
    "surface_container_low":    { "dark": { "color": "#211915" }, "default": { "color": "#fef0eb" }, "light": { "color": "#fef0eb" } },
    "surface_container_high":   { "dark": { "color": "#322824" }, "default": { "color": "#f6e4de" }, "light": { "color": "#f6e4de" } },
    "surface_variant":          { "dark": { "color": "#53433e" }, "default": { "color": "#f5ded6" }, "light": { "color": "#f5ded6" } },
    "on_surface_variant":       { "dark": { "color": "#d8c2ba" }, "default": { "color": "#53433e" }, "light": { "color": "#53433e" } },
    "outline":                  { "dark": { "color": "#a08d86" }, "default": { "color": "#85736d" }, "light": { "color": "#85736d" } },
    "outline_variant":          { "dark": { "color": "#53433e" }, "default": { "color": "#d8c2ba" }, "light": { "color": "#d8c2ba" } },
    "primary":                  { "dark": { "color": "#ffb598" }, "default": { "color": "#8e4d31" }, "light": { "color": "#8e4d31" } },
    "on_primary":               { "dark": { "color": "#552008" }, "default": { "color": "#ffffff" }, "light": { "color": "#ffffff" } },
    "primary_container":        { "dark": { "color": "#6e3a24" }, "default": { "color": "#ffdbce" }, "light": { "color": "#ffdbce" } },
    "on_primary_container":     { "dark": { "color": "#ffdbce" }, "default": { "color": "#33120a" }, "light": { "color": "#33120a" } },
    "secondary_container":      { "dark": { "color": "#5d4035" }, "default": { "color": "#ffdbce" }, "light": { "color": "#ffdbce" } },
    "tertiary":                 { "dark": { "color": "#d3c78e" }, "default": { "color": "#685f30" }, "light": { "color": "#685f30" } },
    "error":                    { "dark": { "color": "#ffb4ab" }, "default": { "color": "#93000a" }, "light": { "color": "#93000a" } }
  },
  "mode": "light"
}
"##;

    fn env_with(
        dir: &Path,
        swaybg: Option<&Path>,
        systemctl: Option<&Path>,
        matugen: Option<&Path>,
        service: &str,
    ) -> PickEnv {
        PickEnv {
            swaybg: swaybg.map(Path::to_path_buf),
            systemctl: systemctl.map(Path::to_path_buf),
            matugen: matugen.map(Path::to_path_buf),
            service: service.to_string(),
            state_file: dir.join("state/oh-shell/wallpaper"),
            // Short bounds keep the suite fast; the production values are
            // the constants above.
            systemctl_timeout: Duration::from_secs(5),
            matugen_timeout: Duration::from_secs(5),
            ready_grace: Duration::from_millis(30),
        }
    }

    /// The full running-fake env: swaybg/systemctl/matugen logging their
    /// argv, systemctl answering `is-active` with exit 0 (active),
    /// matugen printing the fixture JSON.
    fn running_env(dir: &Path) -> (FakeLog, PickEnv, FakeBin, FakeBin, FakeBin) {
        let log = FakeLog::new(dir);
        // A real swaybg lives until replaced; the fake must survive the
        // readiness grace (then exits on its own to leave no process).
        let swaybg = FakeBin::logging("swaybg", &log.0, "sleep 0.5\n");
        let systemctl = FakeBin::logging(
            "systemctl",
            &log.0,
            "if [ \"$2\" = is-active ]; then exit 0; fi\n",
        );
        let json_path = dir.join("matugen.json");
        std::fs::write(&json_path, MATUGEN_JSON).expect("fixture");
        let matugen = FakeBin::printing("matugen", &json_path);
        let env = env_with(
            dir,
            Some(&swaybg.path),
            Some(&systemctl.path),
            Some(&matugen.path),
            "wallpapers-rotate-fake.service",
        );
        (log, env, swaybg, systemctl, matugen)
    }

    // -----------------------------------------------------------------
    // The wallpapers dir scan
    // -----------------------------------------------------------------

    #[test]
    fn scan_lists_images_sorted_skipping_other_files_and_subdirs() {
        let dir = temp_dir("scan");
        tiny_png_file(&dir, "b.png");
        std::fs::write(dir.join("a.JPG"), b"jpeg-magic-not-needed-for-scan").expect("write");
        std::fs::write(dir.join("c.jpeg"), b"x").expect("write");
        std::fs::write(dir.join("notes.txt"), b"nope").expect("write");
        std::fs::create_dir_all(dir.join("nested")).expect("dir");
        tiny_png_file(&dir.join("nested"), "d.png");
        let paths = scan_wallpaper_dir(&dir);
        let names: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.JPG", "b.png", "c.jpeg"], "images only, name order");
        assert!(scan_wallpaper_dir(&dir.join("missing")).is_empty(), "a missing dir scans empty");
        cleanup(&dir);
    }

    #[test]
    fn scan_caps_the_listing_so_a_huge_folder_stays_bounded() {
        let dir = temp_dir("scan-cap");
        for i in 0..(SCAN_MAX + 10) {
            std::fs::write(dir.join(format!("w{i:04}.png")), b"x").expect("write");
        }
        assert_eq!(scan_wallpaper_dir(&dir).len(), SCAN_MAX);
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // Thumbnail decode (bounded, off the event loop — the worker's path)
    // -----------------------------------------------------------------

    #[test]
    fn decode_bounds_a_large_image_to_the_thumb_box_keeping_aspect() {
        let dir = temp_dir("thumb");
        let mut pixmap = tiny_skia::Pixmap::new(1600, 900).expect("pixmap");
        for pixel in pixmap.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(10, 20, 30, 255).expect("opaque");
        }
        let path = dir.join("big.png");
        std::fs::write(&path, pixmap.encode_png().expect("encode")).expect("write");
        let thumb = decode_thumbnail_file(&path).expect("decodes");
        assert!(thumb.width().max(thumb.height()) <= THUMB_BOX, "bounded to the box");
        assert_eq!((thumb.width(), thumb.height()), (THUMB_BOX, 432), "16:9 aspect kept");
        cleanup(&dir);
    }

    #[test]
    fn real_wallpaper_sizes_decode_for_the_carousel() {
        // F17 T11 S15: the caps are tuned for REMOTE cover art (4 MiB, 4 MP)
        // but the thumbnails decode the USER's own folder — the real
        // ~/Pictures/Wallpapers holds 4K/8K PNGs and multi-megabyte JPEGs
        // that painted the placeholder for most of the carousel. Hermetic
        // stand-ins at the same sizes: a 3840x2160 (8.3 MP) PNG and a
        // >4 MiB PNG decode now; the thumbnail stays bounded.
        let dir = temp_dir("real-size");
        let mut four_k = tiny_skia::Pixmap::new(3840, 2160).expect("4k pixmap");
        for pixel in four_k.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(10, 20, 30, 255).expect("opaque");
        }
        let path = dir.join("four-k.png");
        std::fs::write(&path, four_k.encode_png().expect("encode")).expect("write");
        let thumb = decode_thumbnail_file(&path).expect("a 4K PNG decodes");
        assert_eq!((thumb.width(), thumb.height()), (THUMB_BOX, THUMB_BOX * 9 / 16));
        // Over the byte cap too: a noisy (incompressible) PNG at a small
        // size — pixels tiny, bytes big, the old MAX_BYTES killed it.
        let mut noisy = tiny_skia::Pixmap::new(1400, 1400).expect("pixmap");
        let mut seed = 0x12345678u32;
        for pixel in noisy.pixels_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let (r, g, b) = ((seed >> 16) as u8, (seed >> 8) as u8, seed as u8);
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(r, g, b, 255).expect("opaque");
        }
        let path = dir.join("five-mib.png");
        std::fs::write(&path, noisy.encode_png().expect("encode")).expect("write");
        let size = std::fs::metadata(&path).expect("meta").len();
        assert!(
            size > crate::artwork::MAX_BYTES as u64,
            "fixture must exceed the cover byte cap (got {size})"
        );
        let thumb = decode_thumbnail_file(&path).expect("a >4MiB PNG decodes");
        assert_eq!((thumb.width(), thumb.height()), (THUMB_BOX, THUMB_BOX));
        cleanup(&dir);
    }

    /// The cover path keeps its tight caps: `decode_artwork` is the
    /// NETWORK path and must not loosen with the carousel's.
    #[test]
    fn the_cover_path_keeps_its_tight_caps() {
        let mut pixmap = tiny_skia::Pixmap::new(3000, 3000).expect("pixmap");
        for pixel in pixmap.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(1, 2, 3, 255).expect("opaque");
        }
        let bytes = pixmap.encode_png().expect("encode");
        assert!(
            matches!(
                crate::artwork::decode_artwork(&bytes),
                Err(crate::artwork::ArtworkError::BadDimensions)
            ),
            "9 MP stays over the cover path's 4 MP budget"
        );
    }

    /// F17 T11 S15: the offscreen render diagnostic over the REAL folder.
    /// Read-only; runs with `cargo test -- --ignored real_wallpaper`
    /// (documented in the README). Soft-skips on a machine without the
    /// folder; on the F17 laptop it decodes every listed file and
    /// offscreen-renders the carousel, pinning: every decodable file
    /// yields a thumbnail (never the placeholder), every slot shows ITS
    /// OWN image (mean-color correspondence per slot), and the crop keeps
    /// the thumbnail's colors across scales 1 and 2.
    #[test]
    #[ignore = "reads the live ~/Pictures/Wallpapers (read-only diagnostic)"]
    fn real_wallpaper_corpus_renders_offscreen() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            eprintln!("diagnostic skip: no HOME");
            return;
        };
        let dir = home.join("Pictures").join("Wallpapers");
        if !dir.is_dir() {
            eprintln!("diagnostic skip: no {dir:?}");
            return;
        }
        let paths = scan_wallpaper_dir(&dir);
        eprintln!("diagnostic: {} files listed from {dir:?}", paths.len());
        assert!(!paths.is_empty(), "the real folder lists some images");

        // 1. Every listed file decodes (the old caps failed 20+ of the
        //    real 60 with TooLarge/BadDimensions).
        let mut entries = Vec::new();
        for path in &paths {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match decode_thumbnail_file(path) {
                Ok(pixmap) => {
                    assert!(
                        pixmap.width() <= THUMB_BOX && pixmap.height() <= THUMB_BOX,
                        "{name}: thumb exceeds the box"
                    );
                    entries.push(crate::render::launcher::WallpaperThumb {
                        path: path.clone(),
                        name: name.clone(),
                        thumb: Some(std::sync::Arc::new(pixmap)),
                    });
                }
                Err(err) => panic!("{name}: the real file must decode, got {err}"),
            }
        }

        // 2. Offscreen renders at scales 1 and 2: every slot paints its
        //    own image (the mean color of the slot matches the mean of
        //    ITS decoded thumbnail within a crop tolerance), and no
        //    decodable slot shows the placeholder card.
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        let config = crate::render::BarConfig::new(doc).expect("the preset resolves");
        let mut engine = crate::render::TextEngine::new();
        for scale in [1.0, 2.0] {
            // The page width fits the max visible path.
            let width = crate::render::launcher::carousel_drawer_width(4096.0, entries.len());
            let height = crate::render::launcher::measured_wallpaper_height();
            let dir_label = dir.to_string_lossy().into_owned();
            let page = crate::render::launcher::WallpaperPage {
                entries: &entries,
                query: ">wallpaper ",
                selected: entries.len() / 2,
                width,
                dir: dir_label.as_str(),
            };
            let mut pixmap = tiny_skia::Pixmap::new(
                (width * scale).ceil() as u32,
                (height * scale).ceil() as u32,
            )
            .expect("page canvas");
            let layout = crate::render::launcher::paint_wallpaper(
                &mut pixmap,
                &mut engine,
                &page,
                &config,
                scale,
            );
            assert_eq!(layout.items.len(), entries.len().min(9), "the visible path renders");
            for item in &layout.items {
                let entry = &entries[item.row];
                let thumb = entry.thumb.as_ref().expect("decoded above");
                let inset = (item.rect.2
                    - if item.row == page.selected {
                        crate::render::launcher::WALL_ITEM
                    } else {
                        crate::render::launcher::WALL_ITEM * 0.8
                    })
                    / 2.0;
                let image = (
                    ((item.rect.0 + inset) * scale) as u32,
                    ((crate::render::launcher::PAD + crate::render::launcher::WALL_TOP) * scale)
                        as u32,
                    ((item.rect.2 - 2.0 * inset) * scale) as u32,
                    (crate::render::launcher::WALL_IMG_H * scale) as u32,
                );
                let slot_mean = mean_color(&pixmap, image);
                let thumb_mean = mean_color(
                    thumb,
                    (0, 0, thumb.width(), thumb.height()),
                );
                let drift = |a: u8, b: u8| (i32::from(a) - i32::from(b)).unsigned_abs();
                assert!(
                    drift(slot_mean.0, thumb_mean.0) < 60
                        && drift(slot_mean.1, thumb_mean.1) < 60
                        && drift(slot_mean.2, thumb_mean.2) < 60,
                    "scale {scale}: slot {} shows ITS image (slot {slot_mean:?} vs thumb {thumb_mean:?})",
                    entry.name
                );
            }
        }
        eprintln!("diagnostic: {} files decode and render offscreen", entries.len());
    }

    /// The mean non-transparent color of one (x, y, w, h) rect in device px.
    fn mean_color(
        pixmap: &tiny_skia::Pixmap,
        rect: (u32, u32, u32, u32),
    ) -> (u8, u8, u8) {
        let (x0, y0, w, h) = rect;
        let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
        for y in y0..(y0 + h).min(pixmap.height()) {
            for x in x0..(x0 + w).min(pixmap.width()) {
                let Some(color) = pixmap.pixel(x, y) else { continue };
                if color.alpha() < 128 {
                    continue;
                }
                r += u64::from(color.red());
                g += u64::from(color.green());
                b += u64::from(color.blue());
                n += 1;
            }
        }
        if n == 0 {
            return (0, 0, 0);
        }
        ((r / n) as u8, (g / n) as u8, (b / n) as u8)
    }

    #[test]
    fn decode_rejects_non_images_without_panicking() {
        let dir = temp_dir("thumb-bad");
        let path = dir.join("junk.png");
        std::fs::write(&path, b"definitely not an image").expect("write");
        assert!(decode_thumbnail_file(&path).is_err());
        assert!(decode_thumbnail_file(&dir.join("missing.png")).is_err());
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // matugen: the real JSON shape, the token mapping, the contrast
    // -----------------------------------------------------------------

    #[test]
    fn matugen_json_parses_the_light_mode_colors() {
        let colors = parse_matugen_json(MATUGEN_JSON, false).expect("fixture parses");
        assert_eq!(colors.surface, "#fff8f6");
        assert_eq!(colors.on_surface, "#231a16");
        assert_eq!(colors.primary, "#8e4d31");
        assert_eq!(colors.on_primary, "#ffffff");
        assert_eq!(colors.surface_container, "#fceae4");
        assert_eq!(colors.surface_container_low, "#fef0eb");
        assert_eq!(colors.surface_container_high, "#f6e4de");
        assert_eq!(colors.on_surface_variant, "#53433e");
        assert_eq!(colors.outline, "#85736d");
        assert_eq!(colors.outline_variant, "#d8c2ba");
        assert_eq!(colors.on_primary_container, "#33120a");
        assert_eq!(colors.secondary_container, "#ffdbce");
        assert_eq!(colors.tertiary, "#685f30");
        assert_eq!(colors.error, "#93000a");
    }

    /// A wallpaper file of ONE solid colour: a controllable luminance
    /// source for the scheme-mode decision (dark or light image).
    fn solid_png_file(dir: &Path, name: &str, r: u8, g: u8, b: u8) -> PathBuf {
        let mut pixmap = tiny_skia::Pixmap::new(32, 32).expect("pixmap");
        for pixel in pixmap.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(r, g, b, 255).expect("opaque");
        }
        let path = dir.join(name);
        std::fs::write(&path, pixmap.encode_png().expect("encode")).expect("write");
        path
    }

    #[test]
    fn matugen_json_parses_the_requested_scheme_mode() {
        // S20: the mode is a parser argument now — a dark image reads the
        // dark section, a light one the light section, and a role missing
        // its mode falls back to `default` (matugen always emits it).
        let dark = parse_matugen_json(MATUGEN_JSON, true).expect("fixture parses");
        assert_eq!(dark.surface, "#1a110e");
        assert_eq!(dark.on_surface, "#f1dfd9");
        assert_eq!(dark.surface_container, "#271e1a");
        assert_eq!(dark.primary, "#ffb598");
        assert_eq!(dark.on_primary, "#552008");
        let mut default_only = String::from("{\"colors\": {");
        for (index, role) in [
            "surface", "on_surface", "surface_container", "surface_container_low",
            "surface_container_high", "surface_variant", "on_surface_variant",
            "outline", "outline_variant", "primary", "on_primary",
            "primary_container", "on_primary_container", "secondary_container",
            "tertiary", "error",
        ]
        .iter()
        .enumerate()
        {
            let comma = if index + 1 < 16 { "," } else { "" };
            default_only.push_str(&format!(
                "\"{role}\": {{\"default\": {{\"color\": \"#abcdef\"}}}}{comma}"
            ));
        }
        default_only.push_str("}}");
        let colors = parse_matugen_json(&default_only, true).expect("default fallback");
        assert_eq!(colors.surface, "#abcdef");
    }

    #[test]
    fn matugen_json_needs_every_mapped_role_and_garbage_is_none() {
        // A partial JSON is a failed run: the mapping needs every role,
        // so the caller keeps the current theme instead of a half one.
        let minimal = r##"{"colors": {"surface": {"default": {"color": "#abcdef"}}}}"##;
        assert!(parse_matugen_json(minimal, false).is_none());
        assert!(parse_matugen_json("not json at all", false).is_none());
        assert!(parse_matugen_json("{}", false).is_none());
    }

    /// The spawned fake logs from its own process, so the log line lands
    /// asynchronously after `spawn` returns: wait for it, bounded.
    fn wait_for_log(log: &FakeLog, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if log.lines().iter().any(|line| line.contains(needle)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no log line containing {needle:?}: {:?}", log.lines());
    }

    #[test]
    fn the_theme_mapping_covers_every_color_token_the_desktop_renders() {
        let colors = parse_matugen_json(MATUGEN_JSON, false).expect("fixture parses");
        let mut map = map_theme_tokens(&colors, false);
        map.sort();
        let mut expected: Vec<&str> = [
            "bg", "fg", "accent", "hover", "card", "muted", "on_accent",
            "urgent", "pill", "selected", "divider", "faint", "accent_deep",
            "blush", "track", "umber", "olive",
        ]
        .to_vec();
        expected.sort_unstable();
        let keys: Vec<&str> = map.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, expected, "no preset color token may stay stale");
        let value = |key: &str| map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).unwrap();
        // S20: the light paper is the TINTED primary container — a colour
        // the eye reads as "from the image" — never the near-white surface
        // the old mapping used (S20's exact complaint: no visible change).
        assert_eq!(value("bg"), "#ffdbce", "perceived paper from primary_container");
        assert_eq!(value("fg"), "#33120a", "ink from on_primary_container");
        assert_eq!(value("accent"), "#8e4d31", "primary");
        assert_eq!(value("hover"), "#fef0eb", "surface_container_low");
        assert_eq!(value("card"), "#fceae4", "surface_container");
        assert_eq!(value("pill"), "#fceae4", "surface_container");
        assert_eq!(value("muted"), "#53433e", "on_surface_variant");
        assert_eq!(value("on_accent"), "#ffffff", "on_primary");
        assert_eq!(value("urgent"), "#93000a", "error");
        assert_eq!(value("accent_deep"), "#33120a", "on_primary_container");
        // The image-derived SURFACES are never touched by the contrast
        // pass: only ink tokens adjust, so the wallpaper stays in the bg.
        assert_eq!(value("divider"), "#d8c2ba", "outline_variant");
        assert_eq!(value("track"), "#ffdbce", "secondary_container");
    }

    #[test]
    fn the_dark_mapping_takes_a_tinted_dark_surface() {
        // S20: a dark image must give a DARK, visibly tinted shell — the
        // dark surface container family, not a near-black default. The
        // fixture's warm image lands as a warm dark brown container.
        let colors = parse_matugen_json(MATUGEN_JSON, true).expect("fixture parses");
        let map = map_theme_tokens(&colors, true);
        let value = |key: &str| {
            map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).expect("token")
        };
        assert_eq!(value("bg"), "#271e1a", "dark paper from surface_container");
        assert_eq!(value("fg"), "#f1dfd9", "ink from on_surface");
        assert_eq!(value("card"), "#322824", "surface_container_high");
        assert_eq!(value("hover"), "#322824", "surface_container_high");
        assert_eq!(value("pill"), "#322824", "surface_container_high");
        assert_eq!(value("accent"), "#ffb598", "primary");
        assert_eq!(value("accent_deep"), "#ffdbce", "on_primary_container");
        // The background is VISIBLY dark: its WCAG luminance sits well
        // under a quarter of white.
        let bg = value("bg");
        let channel = |i: usize| {
            let digits = bg.strip_prefix('#').expect("hex");
            u8::from_str_radix(&digits[i..i + 2], 16).expect("hex")
        };
        let lum = 0.2126 * contrast_channel(channel(0))
            + 0.7152 * contrast_channel(channel(2))
            + 0.0722 * contrast_channel(channel(4));
        assert!(lum < 0.25, "dark paper ({bg}) must be perceived dark: {lum}");
        // And it carries the image's tint: channels are not equal.
        let spread = [
            channel(0).abs_diff(channel(2)),
            channel(2).abs_diff(channel(4)),
            channel(0).abs_diff(channel(4)),
        ];
        assert!(spread.iter().max().copied().unwrap_or(0) >= 4, "tinted, not gray");
    }

    #[test]
    fn the_scheme_mode_follows_the_image_luminance() {
        // S20: the mode comes from the already-decoded thumbnail — mean
        // WCAG luminance, 0.5 threshold. Synthetic extremes and mixes.
        let mut dark = tiny_skia::Pixmap::new(8, 8).expect("pixmap");
        for pixel in dark.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(10, 10, 12, 255).expect("opaque");
        }
        assert!(image_prefers_dark(&dark), "a near-black image is dark");
        let mut light = tiny_skia::Pixmap::new(8, 8).expect("pixmap");
        for pixel in light.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(240, 240, 244, 255).expect("opaque");
        }
        assert!(!image_prefers_dark(&light), "a near-white image is light");
        // A real mix: half black, half white — the mean sits on the line;
        // the exact side is pinned so the decision stays deterministic.
        let mut split = tiny_skia::Pixmap::new(8, 8).expect("pixmap");
        for (index, pixel) in split.pixels_mut().iter_mut().enumerate() {
            *pixel = if index < 32 {
                tiny_skia::PremultipliedColorU8::from_rgba(255, 255, 255, 255).expect("opaque")
            } else {
                tiny_skia::PremultipliedColorU8::from_rgba(0, 0, 0, 255).expect("opaque")
            };
        }
        assert_eq!(image_prefers_dark(&split), false, "the white half wins the mean");
        // Alpha never counts: a transparent image is neither dark nor the
        // panic path — it just decides like its (empty) colour says.
        let mut clear = tiny_skia::Pixmap::new(4, 4).expect("pixmap");
        for pixel in clear.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(0, 0, 0, 0).expect("clear");
        }
        let _ = image_prefers_dark(&clear);
    }

    #[test]
    fn the_theme_mapping_keeps_readable_light_contrast() {
        let colors = parse_matugen_json(MATUGEN_JSON, false).expect("fixture parses");
        let map = map_theme_tokens(&colors, false);
        let value = |key: &str| {
            map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).expect("token")
        };
        // WCAG relative-luminance contrast of the pairs that carry text:
        // the paper/ink pair and the accent/content pair must stay
        // readable (light mode's own guarantee, pinned here so a mapping
        // change can never silently break it).
        assert!(contrast_ratio(&value("fg"), &value("bg")) >= 4.5);
        assert!(contrast_ratio(&value("on_accent"), &value("accent")) >= 4.5);
        assert!(contrast_ratio(&value("muted"), &value("bg")) >= 3.0);
        assert!(contrast_ratio(&value("accent_deep"), &value("bg")) >= 4.5);
    }

    #[test]
    fn the_enforced_palette_keeps_every_text_and_icon_pair_readable() {
        // S20's contract, both schemes: every ink-on-its-surface pair the
        // renderers draw (text AND icon glyphs) keeps >= 4.5:1 after the
        // in-code enforcement, and the image-derived surfaces survived
        // untouched (only ink adjusts).
        for dark in [true, false] {
            let colors = parse_matugen_json(MATUGEN_JSON, dark).expect("fixture parses");
            let map = map_theme_tokens(&colors, dark);
            let value = |key: &str| {
                map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).expect("token")
            };
            let pairs = [
                ("fg", "bg"),
                ("muted", "bg"),
                ("accent", "bg"),
                ("accent_deep", "bg"),
                ("urgent", "bg"),
                ("olive", "bg"),
                ("faint", "bg"),
                ("fg", "card"),
                ("muted", "card"),
                ("fg", "hover"),
                ("fg", "pill"),
                ("fg", "selected"),
                ("on_accent", "accent"),
            ];
            for (ink, surface) in pairs {
                let ratio = contrast_ratio(&value(ink), &value(surface));
                assert!(
                    ratio >= 4.5,
                    "{} scheme: {} on {} = {ratio:.2}",
                    if dark { "dark" } else { "light" },
                    ink,
                    surface
                );
            }
            // The surfaces that give the shell its image colour stay.
            let expected_bg = if dark { "#271e1a" } else { "#ffdbce" };
            assert_eq!(value("bg"), expected_bg, "the paper keeps the image's colour");
            assert_eq!(value("card"), if dark { "#322824" } else { "#fceae4" });
            assert_eq!(value("accent"), if dark { "#ffb598" } else { "#8e4d31" });
        }
    }

    #[test]
    fn the_contrast_enforcer_fixes_adversarial_palettes_and_keeps_passing_inks() {
        // Synthetic adversarial palettes (not from matugen): an ink that
        // fails its surface gets nudged just far enough; an ink that
        // already passes is left byte-identical (no needless churn).
        let mut map: Vec<(&'static str, String)> = vec![
            ("bg", "#808080".into()),
            ("fg", "#7d7d7d".into()),      // 1.05 — unreadable
            ("muted", "#5a5a5a".into()),    // fails on gray
            ("accent", "#a3a3a3".into()),   // surface for on_accent
            ("on_accent", "#fdfdfd".into()), // 1.6 on #a3a3a3
            ("faint", "#111111".into()),    // 13.6 — passes, must not move
        ];
        enforce_ink_contrast(&mut map);
        let value = |key: &str| {
            map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).expect("token")
        };
        assert!(contrast_ratio(&value("fg"), "#808080") >= 4.5);
        assert!(contrast_ratio(&value("muted"), "#808080") >= 4.5);
        assert!(contrast_ratio(&value("on_accent"), &value("accent")) >= 4.5);
        // #808080's luminance admits black (4.6) better than white (3.9):
        // the failing light-gray inks must have gone DARKER, not lighter.
        let channel = |hex: &str, i: usize| {
            let digits = hex.strip_prefix('#').expect("hex");
            u8::from_str_radix(&digits[i..i + 2], 16).expect("hex")
        };
        assert!(
            channel(&value("fg"), 0) < 0x7d,
            "fg darkened toward the readable side: {}",
            value("fg")
        );
        assert_eq!(value("faint"), "#111111", "a passing ink is untouched");
        // The pure surface tokens are never adjusted. (accent is BOTH an
        // ink on the paper and on_accent's surface: as an ink it must be
        // enforced too — 1.56:1 on this gray would be unreadable — so it
        // legitimately moves, and on_accent then passes against the
        // enforced accent.)
        assert_eq!(value("bg"), "#808080");
        assert!(
            contrast_ratio(&value("accent"), "#808080") >= 4.5,
            "the accent ink was enforced: {}",
            value("accent")
        );
        assert!(contrast_ratio(&value("on_accent"), &value("accent")) >= 4.5);
    }

    #[test]
    fn a_pick_derives_the_scheme_from_the_image_and_enforces_contrast() {
        // The whole S20 path through the worker: a DARK image pick reads
        // the dark matugen section (the fake prints the fixture's both
        // modes) and the report carries the enforced palette.
        let dir = temp_dir("pick-mode");
        let (_log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let dark_image = solid_png_file(&dir, "dark.png", 12, 10, 14);
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&dark_image, &env, &own, true);
        assert!(report.drew);
        assert_eq!(report.scheme_dark, Some(true), "a near-black image picks dark");
        let theme = report.theme.expect("the dark theme derives");
        let value = |key: &str| {
            theme.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).expect("token")
        };
        assert_eq!(value("bg"), "#271e1a", "the dark surface container is the paper");
        assert!(contrast_ratio(&value("fg"), &value("bg")) >= 4.5);
        // A light image picks the light section.
        let light_image = solid_png_file(&dir, "light.png", 245, 243, 240);
        let report = apply_pick(&light_image, &env, &own, true);
        assert_eq!(report.scheme_dark, Some(false));
        let theme = report.theme.expect("the light theme derives");
        let value = |key: &str| {
            theme.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).expect("token")
        };
        assert_eq!(value("bg"), "#ffdbce", "the tinted primary container is the paper");
        cleanup(&dir);
    }

    /// WCAG 2.x relative-luminance contrast ratio between two `#rrggbb`
    /// colors (the test's own reading of the spec).
    fn contrast_ratio(a: &str, b: &str) -> f64 {
        fn luminance(hex: &str) -> f64 {
            let digits = hex.strip_prefix('#').expect("hex");
            let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).expect("hex");
            0.2126 * contrast_channel(byte(0)) + 0.7152 * contrast_channel(byte(2)) + 0.0722 * contrast_channel(byte(4))
        }
        let (la, lb) = (luminance(a), luminance(b));
        let (hi, lo) = (la.max(lb), la.min(lb));
        (hi + 0.05) / (lo + 0.05)
    }

    /// One sRGB channel byte through WCAG's linearization.
    fn contrast_channel(digits: u8) -> f64 {
        let c = f64::from(digits) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    // -----------------------------------------------------------------
    // The pick flow with fakes
    // -----------------------------------------------------------------

    #[test]
    fn a_pick_stops_an_active_service_draws_fill_and_persists() {
        let dir = temp_dir("pick");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(report.stopped_service, "an active rotation service is stopped");
        assert!(report.drew, "swaybg draws the pick");
        assert!(report.persisted, "the pick persists under the state dir");
        assert!(report.theme.is_some(), "matugen derived the theme");
        // Order contract (L10 defect 1): the draw starts and survives
        // BEFORE the rotation service is stopped.
        let lines = log.lines();
        let stop = lines.iter().position(|l| l.contains("stop wallpapers-rotate-fake.service"));
        let draw = lines.iter().position(|l| l.contains("fill") && l.contains("chosen.png"));
        assert!(stop.is_some(), "systemctl stop ran: {lines:?}");
        assert!(draw.is_some(), "swaybg -m fill -i ran: {lines:?}");
        assert!(draw.unwrap() < stop.unwrap(), "the draw survives BEFORE the stop: {lines:?}");
        assert_eq!(load_persisted_pick(&env), Some(image.clone()));
        cleanup(&dir);
    }

    #[test]
    fn a_pick_never_stops_the_service_when_swaybg_is_unavailable() {
        let dir = temp_dir("pick-nosway");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let env = PickEnv { swaybg: None, ..env };
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(!report.drew, "nothing drew");
        assert!(!report.stopped_service, "the rotation service keeps running");
        let lines = log.lines();
        assert!(
            !lines.iter().any(|l| l.contains("stop")),
            "no systemctl stop: {lines:?}"
        );
        cleanup(&dir);
    }

    #[test]
    fn a_pick_of_a_missing_image_leaves_everything_alone() {
        let dir = temp_dir("pick-gone");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let ghost = dir.join("ghost.png"); // never created
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&ghost, &env, &own, true);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(report.theme.is_none(), "no image, no theme");
        assert!(log.lines().is_empty(), "nothing ran: {:?}", log.lines());
        assert!(!env.state_file.exists(), "no state written");
        cleanup(&dir);
    }

    #[test]
    fn a_pick_degrades_without_systemctl_but_still_draws_and_persists() {
        let dir = temp_dir("pick-nosystemd");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let env = PickEnv { systemctl: None, ..env };
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(report.drew && report.persisted, "the pick lands");
        assert!(!report.stopped_service, "nothing to stop with");
        let lines = log.lines();
        assert!(lines.iter().any(|l| l.contains("fill")), "the draw ran: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("stop")), "no stop attempt: {lines:?}");
        cleanup(&dir);
    }

    #[test]
    fn a_failed_matugen_run_keeps_the_wallpaper_and_the_theme() {
        let dir = temp_dir("pick-matu");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let failing = FakeBin::logging("matugen", &log.0, "exit 1\n");
        let env = PickEnv { matugen: Some(failing.path.clone()), ..env };
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(report.drew && report.persisted, "the wallpaper still applies");
        assert!(report.theme.is_none(), "no matugen, theme stays");
        cleanup(&dir);
    }

    #[test]
    fn a_pick_replaces_only_the_swaybg_processes_oh_shell_started() {
        let dir = temp_dir("pick-replace");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        // A previous pick's child: a real process (a fake long-lived swaybg).
        let sleeper = FakeBin::new("swaybg-old", "sleep 30\n");
        let previous = std::process::Command::new(&sleeper.path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn old");
        let own = std::sync::Mutex::new(vec![previous]);
        // The replacement also lives a while, so the test can observe it
        // running before killing it (never a lingering process).
        let long_swaybg = FakeBin::logging("swaybg", &log.0, "sleep 30\n");
        let env = PickEnv { swaybg: Some(long_swaybg.path.clone()), ..env };
        let report = apply_pick(&image, &env, &own, false);
        assert!(report.drew);
        let mut new_child = {
            let mut own = own.lock().expect("lock");
            assert_eq!(own.len(), 1, "exactly one tracked swaybg after the pick");
            own.pop().expect("the new child")
        };
        // The NEW child is alive; the OLD one was killed and reaped.
        assert!(new_child.try_wait().expect("poll new").is_none(), "the new swaybg lives");
        wait_for_log(&log, "fill");
        assert!(log.lines().iter().any(|l| l.contains("fill")), "the new draw ran");
        new_child.kill().expect("stop the test's fake swaybg");
        new_child.wait().expect("reap");
        cleanup(&dir);
    }

    #[test]
    fn a_failed_draw_keeps_the_previous_wallpaper_running() {
        let dir = temp_dir("pick-spawn-fail");
        let env = env_with(&dir, Some(&dir.join("no-such-swaybg")), None, None, "s.service");
        let image = tiny_png_file(&dir, "chosen.png");
        let sleeper = FakeBin::new("swaybg-old", "sleep 30\n");
        let previous = std::process::Command::new(&sleeper.path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn old");
        let own = std::sync::Mutex::new(vec![previous]);
        let report = apply_pick(&image, &env, &own, false);
        assert!(!report.drew, "the spawn failed");
        let mut own = own.lock().expect("lock");
        assert_eq!(own.len(), 1, "the previous swaybg was not killed");
        let mut still = own.pop().expect("previous");
        assert!(still.try_wait().expect("poll").is_none(), "it is still running");
        still.kill().expect("stop the test's fake swaybg");
        still.wait().expect("reap");
        drop(own);
        cleanup(&dir);
    }

    #[test]
    fn the_state_file_round_trips_and_tolerates_dirt() {
        let dir = temp_dir("state");
        let env = env_with(&dir, None, None, None, "s.service");
        let image = PathBuf::from("/tmp/oh-f16-test/walls/x.png");
        persist_pick(&env, &image);
        assert_eq!(load_persisted_pick(&env), Some(image));
        std::fs::write(&env.state_file, "   \n").expect("blank");
        assert_eq!(load_persisted_pick(&env), None, "a blank state file holds no pick");
        let absent = PickEnv {
            state_file: dir.join("state/oh-shell/absent"),
            ..env.clone()
        };
        assert_eq!(load_persisted_pick(&absent), None, "a missing state file holds no pick");
        cleanup(&dir);
    }

    #[test]
    fn the_startup_pin_applies_a_persisted_pick_and_nothing_without_one() {
        let dir = temp_dir("pin");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "pinned.png");
        persist_pick(&env, &image);
        let own = std::sync::Mutex::new(Vec::new());
        let report = startup_pin(&env, &own);
        assert!(report.drew && report.stopped_service, "the pin re-applies");
        assert!(!report.persisted, "the state file is already there");
        wait_for_log(&log, "pinned.png");
        let lines = log.lines();
        let stop = lines.iter().position(|l| l.contains("stop"));
        let draw = lines.iter().position(|l| l.contains("fill") && l.contains("pinned.png"));
        assert!(stop.is_some() && draw.is_some(), "both ran: {lines:?}");

        // No state file: nothing runs, the rotation keeps going.
        let empty_env = PickEnv {
            state_file: dir.join("state/oh-shell/absent"),
            ..env.clone()
        };
        let own2 = std::sync::Mutex::new(Vec::new());
        let quiet = startup_pin(&empty_env, &own2);
        assert!(!quiet.drew && !quiet.stopped_service, "no pick, no action");
        cleanup(&dir);
    }

    #[test]
    fn the_startup_pin_skips_a_pick_whose_image_is_gone() {
        let dir = temp_dir("pin-gone");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        persist_pick(&env, &dir.join("vanished.png"));
        let own = std::sync::Mutex::new(Vec::new());
        let report = startup_pin(&env, &own);
        assert!(!report.drew && !report.stopped_service, "the rotation service keeps running");
        assert!(log.lines().is_empty());
        cleanup(&dir);
    }

    #[test]
    fn binary_resolution_walks_a_given_path_variable_only() {
        let dir = temp_dir("resolve");
        let bin = FakeBin::logging("swaybg", &dir.join("unused.log"), "");
        // Explicit absolute path: used as-is.
        assert_eq!(
            resolve_binary(bin.path.to_str().expect("utf8"), &std::ffi::OsString::new()),
            Some(bin.path.clone())
        );
        // A name found on the passed PATH (the fake's own directory).
        let path_var = std::ffi::OsString::from(format!("/nonexistent:{}", bin.dir.display()));
        assert_eq!(resolve_binary("swaybg", &path_var), Some(bin.path.clone()));
        // Nowhere on the PATH and not a path: unavailable.
        assert_eq!(resolve_binary("swaybg", &std::ffi::OsString::from("/nonexistent")), None);
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // The worker: scans, thumbnails and picks off the event loop
    // -----------------------------------------------------------------

    #[test]
    fn the_queue_puts_a_pick_ahead_of_pending_previews_in_pick_fifo_order() {
        let mut queue = std::collections::VecDeque::new();
        let mut pending = std::collections::HashSet::new();
        let thumb = |name: &str| WallpaperTask::Thumb {
            path: PathBuf::from(name),
            origin: 0,
        };
        enqueue_task(&mut queue, &mut pending, WallpaperTask::Scan {
            dir: PathBuf::from("dir"),
            origin: 0,
        });
        enqueue_task(&mut queue, &mut pending, thumb("a.png"));
        enqueue_task(&mut queue, &mut pending, thumb("b.png"));
        enqueue_task(&mut queue, &mut pending, WallpaperTask::Pick {
            path: PathBuf::from("picked.png"),
            derive_theme: true,
            theme: None,
        });
        let names: Vec<String> = queue.iter().map(|task| match task {
            WallpaperTask::Scan { .. } => "scan".into(),
            WallpaperTask::Thumb { path, .. } => format!("thumb:{}", path.display()),
            WallpaperTask::Pick { path, .. } => format!("pick:{}", path.display()),
            WallpaperTask::Pin => "pin".into(),
        }).collect();
        assert_eq!(
            names,
            vec!["pick:picked.png", "scan", "thumb:a.png", "thumb:b.png"],
            "the pick runs before every queued preview, in-flight job aside"
        );
        // A second pick queues BEHIND the first (FIFO among picks: the
        // newest wallpaper is the one drawn last, and the theme intent
        // generation already gives the newest pick the config).
        enqueue_task(&mut queue, &mut pending, WallpaperTask::Pick {
            path: PathBuf::from("second.png"),
            derive_theme: true,
            theme: None,
        });
        let names: Vec<String> = queue.iter().filter_map(|task| match task {
            WallpaperTask::Pick { path, .. } => Some(format!("pick:{}", path.display())),
            _ => None,
        }).collect();
        assert_eq!(
            names,
            vec!["pick:picked.png", "pick:second.png"],
            "picks keep their own arrival order"
        );
        // A startup pin joins the same jump-the-previews class, FIFO too.
        enqueue_task(&mut queue, &mut pending, WallpaperTask::Pin);
        assert!(matches!(queue.get(2), Some(WallpaperTask::Pin)), "pin after the picks, before the previews");
        // Thumb dedupe still applies for work queued behind the picks.
        enqueue_task(&mut queue, &mut pending, thumb("a.png"));
        let thumbs = queue.iter().filter(|task| matches!(task, WallpaperTask::Thumb { .. })).count();
        assert_eq!(thumbs, 2, "the duplicate thumb never queues twice");
    }

    #[test]
    fn the_worker_runs_a_queued_pick_before_the_pending_thumbs() {
        // End to end on the real worker thread: scan, two thumbs and a
        // pick arrive in that order; the events come back scan, PICK,
        // thumbs — the pick never queues behind decodes.
        let dir = temp_dir("worker-priority");
        let (_log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let a = tiny_png_file(&dir, "a.png");
        let b = tiny_png_file(&dir, "b.png");
        let picked = tiny_png_file(&dir, "picked.png");
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        worker.request(WallpaperTask::Scan { dir: dir.clone(), origin: 0 });
        worker.request(WallpaperTask::Thumb { path: a.clone(), origin: 0 });
        worker.request(WallpaperTask::Thumb { path: b.clone(), origin: 0 });
        worker.request(WallpaperTask::Pick {
            path: picked.clone(),
            derive_theme: false,
            theme: None,
        });
        let mut order: Vec<String> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while order.len() < 4 && Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(WallpaperEvent::Scanned { .. }) => order.push("scan".into()),
                Ok(WallpaperEvent::Thumb { .. }) => order.push("thumb".into()),
                Ok(WallpaperEvent::Picked(_)) => order.push("pick".into()),
                Ok(other) => panic!("unexpected event {other:?}"),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(err) => panic!("channel: {err}"),
            }
        }
        assert_eq!(
            order,
            vec!["pick", "scan", "thumb", "thumb"],
            "the pick cuts ahead of the queued decodes"
        );
        cleanup(&dir);
    }

    #[test]
    fn the_worker_delivers_scan_and_deduped_thumb_events() {
        let dir = temp_dir("worker");
        let image = tiny_png_file(&dir, "w.png");
        std::fs::write(dir.join("note.txt"), b"x").expect("write");
        let (tx, rx) = mpsc::channel();
        let env = env_with(&dir, None, None, None, "s.service");
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        worker.request(WallpaperTask::Scan { dir: dir.clone(), origin: 0 });
        worker.request(WallpaperTask::Thumb { path: image.clone(), origin: 0 });
        worker.request(WallpaperTask::Thumb { path: image.clone(), origin: 0 });
        let mut scanned = false;
        let mut thumbs = 0usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(WallpaperEvent::Scanned { dir: got, paths }) => {
                    assert_eq!(got, dir);
                    assert_eq!(paths, vec![image.clone()], "images only");
                    scanned = true;
                }
                Ok(WallpaperEvent::Thumb { path, thumb }) => {
                    assert_eq!(path, image);
                    assert!(thumb.is_some(), "a decodable image yields a pixmap");
                    thumbs += 1;
                }
                Ok(other) => panic!("unexpected event {other:?}"),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(err) => panic!("channel: {err}"),
            }
        }
        assert!(scanned, "the scan arrived");
        assert_eq!(thumbs, 1, "a repeated thumb request dedupes to one decode");
        cleanup(&dir);
    }

    #[test]
    fn the_worker_delivers_the_pick_report_with_the_theme() {
        let dir = temp_dir("worker-pick");
        let (_log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "picked.png");
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        worker.request(WallpaperTask::Pick {
            path: image.clone(),
            derive_theme: true,
            theme: None,
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut picked = None;
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(WallpaperEvent::Picked(report)) => {
                    picked = Some(report);
                    break;
                }
                Ok(WallpaperEvent::Thumb { .. }) => {}
                Ok(other) => panic!("unexpected event {other:?}"),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(err) => panic!("channel: {err}"),
            }
        }
        let report = picked.expect("the pick event arrived");
        assert!(report.drew && report.stopped_service && report.persisted);
        assert!(report.theme.is_some());
        // S21: every phase is measured on the report, so the latency work
        // can attribute the seconds (decode gate, draw, matugen).
        assert!(report.phases.decode > Duration::ZERO, "the decode gate is timed");
        assert!(report.phases.draw > Duration::ZERO, "the draw is timed");
        assert!(report.phases.theme > Duration::ZERO, "the theme derivation is timed");
        assert!(report.scheme_dark.is_some(), "the scheme decision is reported");
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // L10 defects: the draw is proven before anything is given up
    // -----------------------------------------------------------------

    #[test]
    fn a_non_executable_swaybg_is_unavailable_so_nothing_is_stopped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("pick-noexec");
        let (log, env, swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        std::fs::set_permissions(&swaybg.path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod");
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, false);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(log.lines().is_empty(), "nothing ran: {:?}", log.lines());
        assert!(!env.state_file.exists(), "a failed draw is never persisted");
        cleanup(&dir);
    }

    #[test]
    fn a_swaybg_that_dies_on_start_keeps_the_service_and_the_previous_wallpaper() {
        let dir = temp_dir("pick-dies");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let crashing = FakeBin::logging("swaybg", &log.0, "exit 1\n");
        let env = PickEnv { swaybg: Some(crashing.path.clone()), ..env };
        let image = tiny_png_file(&dir, "chosen.png");
        let sleeper = FakeBin::new("swaybg-old", "sleep 30\n");
        let previous = std::process::Command::new(&sleeper.path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn old");
        let own = std::sync::Mutex::new(vec![previous]);
        let report = apply_pick(&image, &env, &own, false);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(
            !log.lines().iter().any(|line| line.contains("stop")),
            "the rotation service is never stopped for a failed draw: {:?}",
            log.lines()
        );
        let mut own = own.lock().expect("lock");
        assert_eq!(own.len(), 1, "the previous wallpaper is not killed");
        let mut still = own.pop().expect("previous");
        assert!(still.try_wait().expect("poll").is_none(), "it still runs");
        still.kill().expect("stop");
        still.wait().expect("reap");
        drop(own);
        cleanup(&dir);
    }

    #[test]
    fn a_replacement_that_dies_after_the_stop_is_rolled_back_and_never_persisted() {
        let dir = temp_dir("pick-dies-after-stop");
        let log = FakeLog::new(&dir);
        let gate = dir.join("stop-gate");
        let dead = dir.join("replacement-dead");
        // The replacement survives the readiness grace, then dies exactly
        // once the stop has run: stop creates the gate and waits for the
        // death marker, so the post-stop re-check is deterministic.
        let swaybg = FakeBin::logging(
            "swaybg",
            &log.0,
            &format!(
                "while [ ! -f '{}' ]; do sleep 0.01; done\n: > '{}'\nexit 1\n",
                gate.display(),
                dead.display()
            ),
        );
        let systemctl = FakeBin::logging(
            "systemctl",
            &log.0,
            &format!(
                "if [ \"$2\" = is-active ]; then exit 0; fi\nif [ \"$2\" = stop ]; then : > '{}'; while [ ! -f '{}' ]; do sleep 0.01; done; fi\n",
                gate.display(),
                dead.display()
            ),
        );
        let env = env_with(
            &dir,
            Some(&swaybg.path),
            Some(&systemctl.path),
            None,
            "wallpapers-rotate-fake.service",
        );
        let image = tiny_png_file(&dir, "chosen.png");
        let sleeper = FakeBin::new("swaybg-old", "sleep 30\n");
        let previous = std::process::Command::new(&sleeper.path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn old");
        let own = std::sync::Mutex::new(vec![previous]);
        let report = apply_pick(&image, &env, &own, false);
        assert!(!report.drew, "a replacement that died is not a draw");
        assert!(!report.persisted, "a failed draw is never persisted");
        assert!(!report.stopped_service, "the stopped rotation service was started again");
        assert!(!env.state_file.exists(), "no state written");
        let lines = log.lines();
        let stop = lines.iter().position(|l| l.contains("stop wallpapers-rotate-fake.service"));
        let start = lines.iter().position(|l| l.contains("start wallpapers-rotate-fake.service"));
        assert!(stop.is_some() && start.is_some(), "stop then rollback start: {lines:?}");
        assert!(stop.unwrap() < start.unwrap(), "the rollback follows the stop: {lines:?}");
        // The previous wallpaper was never killed.
        let mut own = own.lock().expect("lock");
        assert_eq!(own.len(), 1, "the previous swaybg is untouched");
        let mut still = own.pop().expect("previous");
        assert!(still.try_wait().expect("poll").is_none(), "it still runs");
        still.kill().expect("stop");
        still.wait().expect("reap");
        drop(own);
        cleanup(&dir);
    }

    #[test]
    fn a_pick_of_an_undecodable_image_touches_nothing() {
        let dir = temp_dir("pick-junk");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let junk = dir.join("junk.png");
        std::fs::write(&junk, b"definitely not an image").expect("write");
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&junk, &env, &own, true);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(report.theme.is_none());
        assert!(log.lines().is_empty(), "no process ran: {:?}", log.lines());
        assert!(!env.state_file.exists());
        cleanup(&dir);
    }

    #[test]
    fn a_wedged_systemctl_is_bounded_and_never_wedges_the_pick() {
        let dir = temp_dir("pick-hang-systemctl");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let hanging = FakeBin::logging(
            "systemctl",
            &log.0,
            "if [ \"$2\" = is-active ]; then exit 0; fi\nsleep 30\n",
        );
        let env = PickEnv {
            systemctl: Some(hanging.path.clone()),
            systemctl_timeout: Duration::from_millis(100),
            ..env
        };
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let started = Instant::now();
        let report = apply_pick(&image, &env, &own, false);
        assert!(started.elapsed() < Duration::from_secs(2), "bounded, not 30s");
        assert!(report.drew && report.persisted, "the pick still lands");
        assert!(!report.stopped_service, "a timed-out stop is reported as not stopped");
        cleanup(&dir);
    }

    #[test]
    fn a_wedged_matugen_is_bounded_and_keeps_the_theme() {
        let dir = temp_dir("pick-hang-matugen");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let hanging = FakeBin::logging("matugen", &log.0, "sleep 30\n");
        let env = PickEnv {
            matugen: Some(hanging.path.clone()),
            matugen_timeout: Duration::from_millis(100),
            ..env
        };
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let started = Instant::now();
        let report = apply_pick(&image, &env, &own, true);
        assert!(started.elapsed() < Duration::from_secs(2), "bounded, not 30s");
        assert!(report.drew && report.persisted, "the wallpaper still applies");
        assert!(report.theme.is_none(), "no palette, the theme stays");
        cleanup(&dir);
    }

    #[test]
    fn a_matugen_flooding_output_is_still_bounded_by_the_deadline() {
        // A pipe that never goes quiet must not keep the drain looping past
        // the overall deadline: the flood is discarded, not waited out.
        let dir = temp_dir("pick-flood-matugen");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let flooding = FakeBin::logging(
            "matugen",
            &log.0,
            "exec dd if=/dev/zero bs=65536 count=200000 2>/dev/null\n",
        );
        let env = PickEnv {
            matugen: Some(flooding.path.clone()),
            matugen_timeout: Duration::from_millis(100),
            ..env
        };
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let started = Instant::now();
        let report = apply_pick(&image, &env, &own, true);
        assert!(started.elapsed() < Duration::from_secs(2), "bounded by the deadline");
        assert!(report.drew && report.persisted, "the wallpaper still applies");
        assert!(report.theme.is_none(), "a timed-out flood yields no palette");
        cleanup(&dir);
    }

    #[test]
    fn a_matugen_grandchild_holding_the_pipe_never_detaches_a_reader() {
        let dir = temp_dir("matugen-grandchild");
        let (_log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let json_path = dir.join("matugen.json");
        std::fs::write(&json_path, MATUGEN_JSON).expect("fixture");
        let pid_file = dir.join("grandchild.pid");
        // matugen prints its palette, leaves a grandchild holding the pipe
        // open, and exits successfully: its output is complete, only EOF is
        // delayed. A detached reader would wait out its join deadline.
        let script = format!(
            "cat '{}'\nsleep 30 &\necho $! > '{}'\n",
            json_path.display(),
            pid_file.display()
        );
        let matugen = FakeBin::new("matugen", &script);
        let env = PickEnv {
            matugen: Some(matugen.path.clone()),
            matugen_timeout: Duration::from_secs(5),
            ..env
        };
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let started = Instant::now();
        let report = apply_pick(&image, &env, &own, true);
        let elapsed = started.elapsed();
        // Stop the grandchild before asserting: a failure leaves no process.
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid.trim().parse::<libc::pid_t>() {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        assert!(report.theme.is_some(), "the complete palette is read without EOF");
        assert!(
            elapsed < Duration::from_secs(1),
            "no detached-reader deadline is paid: {elapsed:?}"
        );
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // L10 defects: state, paths, cancellation and serialization
    // -----------------------------------------------------------------

    #[test]
    fn the_state_file_is_atomic_and_lossless_for_non_utf8_paths() {
        use std::ffi::OsString;
        let dir = temp_dir("state-raw");
        let env = env_with(&dir, None, None, None, "s.service");
        let image = PathBuf::from(OsString::from_vec(vec![b'/', b't', b'm', b'p', 0xff, b' ', b'x']));
        assert!(persist_pick(&env, &image));
        assert_eq!(load_persisted_pick(&env), Some(image.clone()));
        let bytes = std::fs::read(&env.state_file).expect("state bytes");
        assert_eq!(bytes.last(), Some(&0), "NUL-terminated, not a lossy display string");
        assert!(bytes.starts_with(image.as_os_str().as_bytes()));
        let leftovers: Vec<_> = std::fs::read_dir(env.state_file.parent().expect("dir"))
            .expect("list")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "no temp file survives");
        cleanup(&dir);
    }

    #[test]
    fn a_relative_wallpaper_path_is_made_absolute_so_a_dash_is_never_an_option() {
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(absolute_path(Path::new("-walls/a.png")), cwd.join("-walls/a.png"));
        assert_eq!(wallpapers_dir(Some("-walls")), Some(cwd.join("-walls")));
        assert_eq!(absolute_path(Path::new("/already/absolute.png")), PathBuf::from("/already/absolute.png"));
    }

    #[test]
    fn the_default_wallpaper_folder_is_oh_shell_wallpapers_pictures_stays_the_fallback() {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set in tests"));
        assert_eq!(
            default_wallpapers_dir(),
            Some(home.join("oh-shell/wallpapers")),
            "S26: the default folder is the shell's own ~/oh-shell/wallpapers"
        );
        assert_eq!(
            legacy_wallpapers_dir(),
            Some(home.join("Pictures/Wallpapers")),
            "the F16 default survives as the fallback for existing setups"
        );
    }

    #[test]
    fn the_default_resolution_uses_pictures_wallpapers_until_the_new_folder_holds_images() {
        let new = temp_dir("resolve-new");
        let legacy = temp_dir("resolve-legacy");
        // Fresh install, both folders empty: the new folder is the answer
        // (the empty state must name the folder the user is asked to fill).
        assert_eq!(resolve_default_wallpapers_dir(&new, Some(&legacy)), new);
        // A missing legacy folder cannot win either.
        let missing = temp_dir("resolve-missing");
        cleanup(&missing);
        assert_eq!(resolve_default_wallpapers_dir(&new, Some(&missing)), new);
        // The legacy folder holds images, the new one does not (every
        // setup carried over from F16): the legacy folder keeps working.
        tiny_png_file(&legacy, "old.png");
        assert_eq!(resolve_default_wallpapers_dir(&new, Some(&legacy)), legacy);
        // One image lands in the new folder: it takes over from then on.
        tiny_png_file(&new, "new.png");
        assert_eq!(resolve_default_wallpapers_dir(&new, Some(&legacy)), new);
        cleanup(&new);
        cleanup(&legacy);
    }

    #[test]
    fn a_configured_wallpapers_dir_wins_even_while_it_holds_nothing() {
        // The user's own choice never falls back: an explicitly configured
        // empty folder keeps the empty state naming itself.
        let configured = "/oh-f22-t22-not-created/walls";
        assert_eq!(wallpapers_dir(Some(configured)), Some(PathBuf::from(configured)));
    }

    #[test]
    fn closing_one_frame_keeps_another_frames_previews_and_every_pick() {
        let mut queue = std::collections::VecDeque::from(vec![
            WallpaperTask::Scan { dir: PathBuf::from("/wall"), origin: 0 },
            WallpaperTask::Thumb { path: PathBuf::from("/a.png"), origin: 0 },
            WallpaperTask::Pick { path: PathBuf::from("/pick.png"), derive_theme: false, theme: None },
            WallpaperTask::Thumb { path: PathBuf::from("/b.png"), origin: 1 },
            WallpaperTask::Pin,
        ]);
        let mut pending = std::collections::HashSet::from([
            (0usize, PathBuf::from("/a.png")),
            (1usize, PathBuf::from("/b.png")),
        ]);
        retain_previews_for_others(&mut queue, &mut pending, 0);
        let remaining: Vec<String> = queue
            .iter()
            .map(|task| match task {
                WallpaperTask::Scan { origin, .. } => format!("scan{origin}"),
                WallpaperTask::Thumb { origin, .. } => format!("thumb{origin}"),
                WallpaperTask::Pick { .. } => "pick".to_string(),
                WallpaperTask::Pin => "pin".to_string(),
            })
            .collect();
        assert_eq!(remaining, ["pick", "thumb1", "pin"]);
        assert_eq!(pending, std::collections::HashSet::from([(1usize, PathBuf::from("/b.png"))]));
    }

    #[test]
    fn removing_a_frame_rebases_the_surviving_preview_origins() {
        let mut queue = std::collections::VecDeque::from(vec![
            WallpaperTask::Scan { dir: PathBuf::from("/wall0"), origin: 0 },
            WallpaperTask::Thumb { path: PathBuf::from("/gone.png"), origin: 1 },
            WallpaperTask::Thumb { path: PathBuf::from("/b.png"), origin: 2 },
            WallpaperTask::Pick { path: PathBuf::from("/pick.png"), derive_theme: false, theme: None },
            WallpaperTask::Scan { dir: PathBuf::from("/wall3"), origin: 3 },
            WallpaperTask::Pin,
        ]);
        let mut pending = std::collections::HashSet::from([
            (0usize, PathBuf::from("/a.png")),
            (1usize, PathBuf::from("/gone.png")),
            (2usize, PathBuf::from("/b.png")),
            (3usize, PathBuf::from("/c.png")),
        ]);
        rebase_preview_origins(&mut queue, &mut pending, 1);
        let remaining: Vec<String> = queue
            .iter()
            .map(|task| match task {
                WallpaperTask::Scan { origin, .. } => format!("scan{origin}"),
                WallpaperTask::Thumb { origin, .. } => format!("thumb{origin}"),
                WallpaperTask::Pick { .. } => "pick".to_string(),
                WallpaperTask::Pin => "pin".to_string(),
            })
            .collect();
        assert_eq!(
            remaining,
            ["scan0", "thumb1", "pick", "scan2", "pin"],
            "the removed frame's previews drop, later origins shift down"
        );
        assert_eq!(
            pending,
            std::collections::HashSet::from([
                (0usize, PathBuf::from("/a.png")),
                (1usize, PathBuf::from("/b.png")),
                (2usize, PathBuf::from("/c.png")),
            ]),
            "pending marks rebase with their frame"
        );
    }

    #[test]
    fn the_startup_pin_and_a_user_pick_are_serialized_old_then_new() {
        let dir = temp_dir("pin-serial");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let old = tiny_png_file(&dir, "old.png");
        let new = tiny_png_file(&dir, "new.png");
        assert!(persist_pick(&env, &old));
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        let own = worker.own_swaybg_handle();
        worker.request(WallpaperTask::Pin);
        worker.request(WallpaperTask::Pick {
            path: new.clone(),
            derive_theme: false,
            theme: None,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut picked = false;
        while Instant::now() < deadline && !picked {
            if let Ok(WallpaperEvent::Picked(_)) = rx.recv_timeout(Duration::from_millis(500)) {
                picked = true;
            }
        }
        assert!(picked, "the pick event arrived after the pin");
        let lines = log.lines();
        let old_at = lines.iter().position(|line| line.contains("old.png")).expect("pin drew");
        let new_at = lines.iter().position(|line| line.contains("new.png")).expect("pick drew");
        assert!(old_at < new_at, "the pin cannot overwrite the newer pick: {lines:?}");
        for mut child in own.lock().expect("lock").drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        cleanup(&dir);
    }

    #[test]
    fn a_late_matugen_never_overwrites_a_newer_theme_intent() {
        let dir = temp_dir("theme-intent");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let gate = dir.join("gate");
        let json_path = dir.join("matugen.json");
        std::fs::write(&json_path, MATUGEN_JSON).expect("fixture");
        let matugen = FakeBin::new(
            "matugen",
            &format!(
                "while [ ! -f '{}' ]; do sleep 0.01; done\ncat '{}'\n",
                gate.display(),
                json_path.display()
            ),
        );
        let config = dir.join("config.toml");
        std::fs::write(&config, crate::theme::DEFAULT_CONFIG).expect("config");
        let env = PickEnv { matugen: Some(matugen.path.clone()), ..env };
        let image = tiny_png_file(&dir, "chosen.png");
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        let intent = worker.intent_handle();
        let own = worker.own_swaybg_handle();
        intent.store(2, std::sync::atomic::Ordering::SeqCst);
        worker.request(WallpaperTask::Pick {
            path: image.clone(),
            derive_theme: true,
            theme: Some(ThemeWrite { generation: 1, config_file: config.clone() }),
        });
        std::fs::write(&gate, b"go").expect("release");
        let report = loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(WallpaperEvent::Picked(report)) => break report,
                Ok(_) => {}
                Err(err) => panic!("no pick event: {err}"),
            }
        };
        assert!(!report.theme_written, "the stale generation is dropped");
        assert_eq!(
            std::fs::read_to_string(&config).expect("config"),
            crate::theme::DEFAULT_CONFIG,
            "the manual (newer) theme is never overwritten"
        );

        // The current generation writes through the atomic, evaluated writer.
        worker.request(WallpaperTask::Pick {
            path: image,
            derive_theme: true,
            theme: Some(ThemeWrite { generation: 2, config_file: config.clone() }),
        });
        let report = loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(WallpaperEvent::Picked(report)) => break report,
                Ok(_) => {}
                Err(err) => panic!("no second pick event: {err}"),
            }
        };
        assert!(report.theme_written);
        let written = std::fs::read_to_string(&config).expect("config");
        // The synthetic pick image is dark by mean luminance: the derived
        // paper is the dark surface container (S20's mode decision).
        assert!(written.contains("bg = \"#271e1a\""), "the derived paper landed: {written}");
        assert!(log.lines().iter().any(|line| line.contains("chosen.png")));
        for mut child in own.lock().expect("lock").drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        cleanup(&dir);
    }

    #[test]
    fn a_no_op_theme_write_still_hands_back_the_evaluated_config() {
        // The palette is already in the file: the write changes nothing, but
        // the shell must still receive the evaluated config (a watcher may
        // not report a same-content write).
        let dir = temp_dir("theme-noop");
        let config = dir.join("config.toml");
        let colors = parse_matugen_json(MATUGEN_JSON, false).expect("fixture parses");
        let palette: Vec<(String, String)> = map_theme_tokens(&colors, false)
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect();
        let seeded = crate::settings::apply_wallpaper_theme(crate::theme::DEFAULT_CONFIG, &palette)
            .expect("seed the theme");
        std::fs::write(&config, &seeded).expect("config");
        let applied = write_theme_palette(&config, &palette, || true);
        assert!(
            applied.is_some(),
            "a no-op write still hands over the evaluated config"
        );
        assert_eq!(
            std::fs::read_to_string(&config).expect("config"),
            seeded,
            "the file itself is untouched"
        );
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // L10 defect 3: exit-with-parent, proven across a real process exit
    // -----------------------------------------------------------------

    #[test]
    fn the_parent_check_compares_the_recorded_pid_not_init() {
        // A shell whose own parent is init (pid 1) is legitimate: only a
        // change from the pid recorded before the fork means reparenting.
        assert!(parent_still_alive(1, 1), "a parent that is init is still the parent");
        assert!(parent_still_alive(4242, 4242));
        assert!(!parent_still_alive(4242, 1), "the child was reparented to init");
        assert!(!parent_still_alive(4242, 4243));
    }

    #[test]
    fn pdeath_child_helper() {
        // Runs only in the nested helper invocation (see the test below):
        // spawn one swaybg through the production path and exit without
        // touching it, so only PR_SET_PDEATHSIG can end it.
        let (Some(swaybg), Some(pid_file)) = (
            std::env::var_os("OH_F16_PDEATH_SWAYBG"),
            std::env::var_os("OH_F16_PDEATH_PIDFILE"),
        ) else {
            return;
        };
        let child = spawn_swaybg(Path::new(&swaybg), Path::new("/tmp/oh-f16-pdeath.png"))
            .expect("spawn the fake swaybg");
        std::fs::write(&pid_file, child.id().to_string()).expect("pid file");
        // `child` drops here: dropping a Child never kills it.
    }

    #[test]
    fn swaybg_exits_with_its_parent_instead_of_accumulating_orphans() {
        let dir = temp_dir("pdeath");
        let sleeper = FakeBin::new("swaybg-pdeath", "sleep 30\n");
        let pid_file = dir.join("child.pid");
        let exe = std::env::current_exe().expect("test executable");
        let status = std::process::Command::new(exe)
            .args(["--exact", "desktop::wallpaper::tests::pdeath_child_helper", "--nocapture"])
            .env("OH_F16_PDEATH_SWAYBG", &sleeper.path)
            .env("OH_F16_PDEATH_PIDFILE", &pid_file)
            .status()
            .expect("run the helper");
        assert!(status.success(), "the helper test passed");
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "the swaybg child died with its parent (no orphan)"
        );
        cleanup(&dir);
    }

    fn cleanup(dir: &Path) {
        // Test scratch lives in the system temp dir; tests remove what
        // they created (the task's temp-dir rule).
        let _ = std::fs::remove_dir_all(dir);
    }

    // -----------------------------------------------------------------
    // Headless peak-RSS measurement over the REAL wallpapers folder.
    // Read-only: the folder is only listed and decoded, never written.
    // F17 memory task: local thumbnail decodes peaked ~400 MB on the
    // 58 MP JPEG; this harness measures the process high-water mark
    // (`/proc/self/status` VmHWM) before and after each decode, with a
    // glibc trim between files so every file's peak is its own. Print
    // only — the assertion-free run IS the measurement.
    // -----------------------------------------------------------------

    /// One memory figure from `/proc/self/status`, in kB.
    fn status_vmem_kb(key: &str) -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix(key)
                && let Some(rest) = rest.trim_start().strip_prefix(':') {
                    let rest = rest.trim().trim_end_matches(" kB").trim();
                    return rest.parse().unwrap_or(0);
                }
        }
        0
    }

    #[test]
    #[ignore = "headless measurement over the user's real wallpapers folder (read-only)"]
    fn wallpaper_thumbnail_peak_rss_over_real_folder() {
        let Some(home) = std::env::var_os("HOME") else {
            eprintln!("no HOME; nothing to measure");
            return;
        };
        let dir = PathBuf::from(home).join("Pictures/Wallpapers");
        let paths = scan_wallpaper_dir(&dir);
        assert!(
            !paths.is_empty(),
            "the measurement needs the real wallpapers folder ({})",
            dir.display()
        );
        eprintln!(
            "== thumbnail peak RSS over {} ({} files, read-only) ==",
            dir.display(),
            paths.len()
        );
        let mut worst_growth_kb = (0u64, String::new());
        for path in &paths {
            let before_hwm = status_vmem_kb("VmHWM");
            let decoded = decode_thumbnail_file(path);
            let after_hwm = status_vmem_kb("VmHWM");
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let dims = decoded
                .as_ref()
                .map(|pixmap| format!("{}x{}", pixmap.width(), pixmap.height()))
                .unwrap_or_else(|_| "UNDECODABLE".to_string());
            let growth = after_hwm.saturating_sub(before_hwm);
            unsafe { libc::malloc_trim(0) };
            let rss_after_trim = status_vmem_kb("VmRSS");
            eprintln!(
                "  HWM {after_hwm:>8} kB (+{growth:>6} kB)  rss-after-trim {rss_after_trim:>8} kB  {dims:>10}  {name}"
            );
            if growth > worst_growth_kb.0 {
                worst_growth_kb = (growth, name);
            }
        }
        eprintln!(
            "== final HWM {} kB; worst single-decode growth {} kB ({}) ==",
            status_vmem_kb("VmHWM"),
            worst_growth_kb.0,
            worst_growth_kb.1
        );
    }

    // -----------------------------------------------------------------
    // Headless pick-latency measurement over the REAL wallpapers folder.
    // Read-only on the folder; fake swaybg/systemctl; the real matugen
    // when installed (its 0.16 s is part of the honest total). S21's
    // before/after evidence: per-phase costs, then the pick's wall time
    // when it is queued behind a carousel burst of thumbnail decodes.
    // Print only — the run IS the measurement.
    // -----------------------------------------------------------------

    /// Kills the fake swaybg children the harness spawned (test hygiene:
    /// nothing survives the run).
    fn kill_tracked(own: &std::sync::Mutex<Vec<Child>>) {
        for mut child in own.lock().expect("lock").drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[test]
    #[ignore = "headless pick-latency measurement over the user's real wallpapers folder (read-only; fake swaybg/systemctl, real matugen)"]
    fn wallpaper_pick_latency_over_real_folder() {
        let Some(home) = std::env::var_os("HOME") else {
            eprintln!("no HOME; nothing to measure");
            return;
        };
        let dir = PathBuf::from(home).join("Pictures/Wallpapers");
        let paths = scan_wallpaper_dir(&dir);
        assert!(!paths.is_empty(), "the measurement needs the real wallpapers folder");
        let scratch = temp_dir("pick-latency");
        let swaybg = FakeBin::logging("swaybg", &scratch.join("latency.log"), "sleep 2\n");
        let systemctl = FakeBin::logging(
            "systemctl",
            &scratch.join("latency.log"),
            "if [ \"$2\" = is-active ]; then exit 3; fi\n",
        );
        let matugen = resolve_binary("matugen", &path_env());
        let env = PickEnv {
            swaybg: Some(swaybg.path.clone()),
            systemctl: Some(systemctl.path.clone()),
            matugen,
            service: "latency-fake.service".into(),
            state_file: scratch.join("state/oh-shell/wallpaper"),
            systemctl_timeout: Duration::from_secs(5),
            matugen_timeout: MATUGEN_TIMEOUT,
            ready_grace: READY_GRACE,
        };
        eprintln!(
            "== pick latency over {} ({} files, read-only; fake swaybg/systemctl; real matugen: {}) ==",
            dir.display(),
            paths.len(),
            env.matugen.is_some()
        );

        // Phase costs, per real image: the pre-draw decode gate and the
        // real matugen run in both scheme modes.
        let mut worst_decode = (0u128, String::new());
        for path in &paths {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let start = Instant::now();
            let decoded = decode_thumbnail_file(path);
            let decode_ms = start.elapsed().as_millis();
            if decode_ms > worst_decode.0 {
                worst_decode = (decode_ms, name.clone());
            }
            let mut matugen_ms = String::from("-");
            if let (Some(matugen), Ok(_)) = (env.matugen.as_ref(), decoded.as_ref()) {
                let dark = decoded.as_ref().map(image_prefers_dark).unwrap_or(false);
                let start = Instant::now();
                let ran = run_matugen(matugen, path, dark, env.matugen_timeout);
                matugen_ms = format!("{}ms({})", start.elapsed().as_millis(), if ran.is_some() { "ok" } else { "FAIL" });
            }
            let dims = decoded
                .as_ref()
                .map(|p| format!("{}x{}", p.width(), p.height()))
                .unwrap_or_else(|_| "UNDECODABLE".into());
            eprintln!("  decode {decode_ms:>5} ms  matugen {matugen_ms:>12}  {dims:>10}  {name}");
        }
        eprintln!("== worst decode {} ms ({}) ==", worst_decode.0, worst_decode.1);

        // The carousel-burst scenario, BOTH orderings, same binary:
        // - "FIFO (before)": the pre-S21 order — the pick queues behind
        //   the burst, so it only STARTS when the last thumb of the burst
        //   is done. Simulated by draining the whole burst first, then
        //   picking (the pick's own phases are identical either way).
        // - "Priority (after)": the pick jumps the queue (current code).
        let burst = paths.iter().take(12).cloned().collect::<Vec<_>>();
        let pick_target = paths[0].clone();

        // BEFORE-order simulation: burst first, then the pick.
        {
            let (tx, rx) = mpsc::channel();
            let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env.clone());
            let own = worker.own_swaybg_handle();
            worker.request(WallpaperTask::Scan { dir: dir.clone(), origin: 0 });
            for path in &burst {
                worker.request(WallpaperTask::Thumb { path: path.clone(), origin: 0 });
            }
            let t0 = Instant::now();
            let mut thumbs = 0usize;
            while thumbs < burst.len() {
                match rx.recv_timeout(Duration::from_secs(60)) {
                    Ok(WallpaperEvent::Thumb { .. }) => thumbs += 1,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            let drain = t0.elapsed();
            let pick_t0 = Instant::now();
            worker.request(WallpaperTask::Pick {
                path: pick_target.clone(),
                derive_theme: true,
                theme: None,
            });
            let mut picked_in = None;
            while picked_in.is_none() {
                match rx.recv_timeout(Duration::from_secs(60)) {
                    Ok(WallpaperEvent::Picked(report)) => {
                        picked_in = Some((pick_t0.elapsed(), report));
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            let (pick_elapsed, report) = picked_in
                .unwrap_or_else(|| (Duration::ZERO, Default::default()));
            eprintln!(
                "== FIFO (before): burst drain {:?} + pick {:?} = TOTAL {:?} (phases decode {:?} / draw {:?} / theme {:?}) ==",
                drain,
                pick_elapsed,
                drain + pick_elapsed,
                report.phases.decode,
                report.phases.draw,
                report.phases.theme,
            );
            kill_tracked(&own);
        }

        // AFTER: the priority queue (current code), same burst, same pick.
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env.clone());
        let own = worker.own_swaybg_handle();
        let t0 = Instant::now();
        worker.request(WallpaperTask::Scan { dir: dir.clone(), origin: 0 });
        for path in &burst {
            worker.request(WallpaperTask::Thumb { path: path.clone(), origin: 0 });
        }
        worker.request(WallpaperTask::Pick {
            path: pick_target,
            derive_theme: true,
            theme: None,
        });
        let mut picked_at = None;
        let mut thumbs_before_pick = 0usize;
        let mut thumbs_total = 0usize;
        let deadline = t0 + Duration::from_secs(120);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(WallpaperEvent::Picked(report)) => {
                    picked_at = Some(t0.elapsed());
                    eprintln!(
                        "== priority (after): pick event at {:?} (phases decode {:?} / draw {:?} / theme {:?}; scheme_dark {:?}) ==",
                        picked_at.unwrap(),
                        report.phases.decode,
                        report.phases.draw,
                        report.phases.theme,
                        report.scheme_dark,
                    );
                }
                Ok(WallpaperEvent::Thumb { .. }) => {
                    thumbs_total += 1;
                    if picked_at.is_none() {
                        thumbs_before_pick += 1;
                    }
                }
                Ok(WallpaperEvent::Scanned { .. }) => {}
                Ok(WallpaperEvent::ThemeApplied { .. }) => {}
                Err(_) => break,
            }
            if picked_at.is_some() && thumbs_total >= burst.len() {
                break;
            }
        }
        eprintln!(
            "== {thumbs_before_pick} of {} thumbs ran ahead of the priority pick ==",
            burst.len()
        );
        kill_tracked(&own);
        cleanup(&scratch);
    }

    #[test]
    #[ignore = "S20 diagnostic: real matugen + enforced palettes + contrast ratios over the user's real wallpapers folder (read-only)"]
    fn wallpaper_themes_over_real_images_keep_contrast() {
        let Some(home) = std::env::var_os("HOME") else {
            eprintln!("no HOME; nothing to measure");
            return;
        };
        let dir = PathBuf::from(home).join("Pictures/Wallpapers");
        let paths = scan_wallpaper_dir(&dir);
        assert!(!paths.is_empty(), "the diagnostic needs the real wallpapers folder");
        let Some(matugen) = resolve_binary("matugen", &path_env()) else {
            eprintln!("matugen not installed; nothing to derive");
            return;
        };
        eprintln!("== S20 palettes over {} (read-only, real matugen) ==", dir.display());
        // Every real image must end with every enforced pair >= 4.5:1
        // (the assertion IS the S20 contract); the samples below are the
        // report's evidence lines.
        let mut worst = (10.0f64, String::new(), String::new());
        let mut samples: Vec<(String, bool, String, String, String, String, f64, String, f64)> = Vec::new();
        for path in &paths {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Ok(pixmap) = decode_thumbnail_file(path) else {
                eprintln!("  UNDECODABLE {name}");
                continue;
            };
            let dark = image_prefers_dark(&pixmap);
            let Some(colors) = run_matugen(&matugen, path, dark, MATUGEN_TIMEOUT) else {
                eprintln!("  MATUGEN FAILED {name}");
                continue;
            };
            let map = map_theme_tokens(&colors, dark);
            let value = |key: &str| {
                map.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.clone())
                    .expect("token")
            };
            let mut worst_pair = (10.0f64, String::new());
            for (ink, surface) in CONTRAST_PAIRS {
                let ratio = contrast_ratio_hex(&value(ink), &value(surface));
                assert!(
                    ratio >= 4.5,
                    "{name}: {ink} on {surface} = {ratio:.2} ({}/{})",
                    value(ink),
                    value(surface)
                );
                if ratio < worst_pair.0 {
                    worst_pair = (ratio, format!("{ink}/{surface}"));
                }
            }
            if worst_pair.0 < worst.0 {
                worst = (worst_pair.0, worst_pair.1.clone(), name.clone());
            }
            samples.push((
                name,
                dark,
                value("bg"),
                value("fg"),
                value("muted"),
                value("accent"),
                worst_pair.0,
                worst_pair.1,
                contrast_ratio_hex(&value("fg"), &value("bg")),
            ));
        }
        for (label, sample) in [
            ("dark", samples.iter().find(|s| s.1)),
            ("light", samples.iter().rev().find(|s| !s.1)),
            ("mid", samples.iter().nth(samples.len() / 2)),
        ] {
            if let Some((name, dark, bg, fg, muted, accent, worst_pair, worst_name, fg_ratio)) = sample {
                eprintln!(
                    "  {label:>5}: {name} (dark={dark}) bg {bg} fg {fg} muted {muted} accent {accent} | fg/bg {fg_ratio:.2}:1, worst {worst_pair:.2}:1 ({worst_name})",
                );
            }
        }
        eprintln!(
            "== worst enforced pair over the corpus: {:.2}:1 ({}) on {} ==",
            worst.0, worst.1, worst.2
        );
    }
}
