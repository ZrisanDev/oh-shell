//! F15 T1: the configurable desktop profile — the optional `[desktop]`
//! table.
//!
//! A generic framed-desktop layout: a vertical rail on one edge, a paper
//! frame around the screen edges, drawers that grow out of the edges with
//! concave fillets, hot edges that peek them open, and the motion timings
//! that drive the transitions. Everything here is geometry, timing and
//! typography — deliberately palette-independent: colors keep flowing
//! through `[tokens]`, so the same profile serves any theme.
//!
//! An absent `[desktop]` table parses to [`DesktopConfig::default`], whose
//! `enabled` is false: the horizontal bar behaves exactly as before. The
//! defaults mirror the Caelestia reference values (rail width 60, frame 6,
//! screen radius 12, drawer radius 25, motion 420/240/220 ms, the
//! Rubik/Cascadia Code pairing) — ordinary bounded knobs, not constants.
//!
//! Parsing plugs into the existing [`crate::config::Document::parse`] table
//! dispatch and reuses its error type and integer helper; there is no
//! parallel parser. Only the cross-check against declared modules needs the
//! whole document, so [`validate_module_refs`] is called from there too.

use std::collections::BTreeMap;

use crate::config::{ConfigError, ModuleDecl};

pub mod profile;

/// Frame geometry, edge reservations and thin-strip rendering (F15 T2).
pub mod frame;

/// F16 T3 (S1): the rail popouts' pure state — hover-opened boxes
/// attached to the rail (audio, active window, tray menus).
pub mod popout;
pub mod wifi;

/// The framed desktop's Wayland surfaces and redraw lifecycle (F15 T4).
pub mod window;

/// Pure per-output drawer state, transitions and peek interactions
/// (F15 T5).
pub mod drawer;
pub mod toasts;

/// F16 T4 (S5): the bottom launcher's typed state — query, ranked results
/// and keyboard decisions (one ranker: the oh-launcher catalog's own
/// search).
pub mod launcher;

/// F16 T4 (S5, L16): the launcher's own layer surface — drawing, keyboard,
/// pointer and the outside-click area, created on open and destroyed on
/// close (the strips never take the keyboard).
pub mod launcher_surface;

/// F16 T5 (S6): the wallpaper pin — the `>wallpaper` picker's scan and
/// thumbnail worker, the pick flow (stop the rotation service, draw with
/// swaybg, persist) and the matugen theme derivation.
pub mod wallpaper;

// ---------------------------------------------------------------------------
// Bounded knobs
// ---------------------------------------------------------------------------

/// `[desktop.rail] width` bounds in px (reference: 60).
pub const RAIL_WIDTH_RANGE: (u32, u32) = (32, 120);
/// `[desktop.frame] border` bounds in px (reference: 6); 0 = no frame.
pub const FRAME_BORDER_RANGE: (u32, u32) = (0, 32);
/// `[desktop.frame] screen_radius` bounds in px (reference: 12).
pub const SCREEN_RADIUS_RANGE: (u32, u32) = (0, 64);
/// `[desktop.frame] drawer_radius` bounds in px (reference: 25).
pub const DRAWER_RADIUS_RANGE: (u32, u32) = (0, 64);
/// Every `[desktop.motion]` duration bound in ms (reference: 420/240/220).
pub const MOTION_MS_RANGE: (u32, u32) = (0, 2000);
/// Longest accepted font family name.
pub const FONT_NAME_MAX_CHARS: usize = 64;
/// Rail sections accepted per document (order is meaningful).
pub const MAX_RAIL_GROUPS: usize = 8;
/// Longest accepted rail group name.
pub const GROUP_NAME_MAX_CHARS: usize = 32;
/// Modules accepted per rail group.
pub const MAX_MODULES_PER_GROUP: usize = 12;
/// `[desktop.rail] min_workspaces` bounds (reference: clamps to 5, at
/// most 10 slots on the pill).
pub const WORKSPACE_SLOTS_RANGE: (u32, u32) = (0, 10);
/// Longest accepted rail icon name / layout label.
pub const RAIL_TEXT_MAX_CHARS: usize = 64;
/// Longest accepted wallpapers folder path (`[desktop.launcher]`).
pub const WALLPAPERS_DIR_MAX_CHARS: usize = 512;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// The `[desktop]` table: one framed-desktop profile.
///
/// Absent table = [`DesktopConfig::default`] — `enabled` false, so the
/// unchanged horizontal bar. No color lives here: the palette is whatever
/// `[tokens]` declares, keeping the layout reusable across themes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopConfig {
    /// Whether the framed desktop profile is active at all.
    pub enabled: bool,
    /// The vertical rail (the reference bar) and its sections.
    pub rail: RailConfig,
    /// The frame around the screen and the two corner radii.
    pub frame: FrameConfig,
    /// Drawers peek open while the pointer rests near a screen edge.
    pub hot_edges: bool,
    /// Transition durations for drawers and hover-off.
    pub motion: MotionConfig,
    /// Font families for the desktop surfaces, with a fallback.
    pub fonts: FontConfig,
    /// The bottom launcher's own knobs (T5): the wallpapers folder the
    /// `>wallpaper` carousel scans.
    pub launcher: LauncherConfig,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            rail: RailConfig::default(),
            frame: FrameConfig::default(),
            hot_edges: true,
            motion: MotionConfig::default(),
            fonts: FontConfig::default(),
            launcher: LauncherConfig::default(),
        }
    }
}

/// `[desktop.rail]`: the vertical rail width plus its sections, top to
/// bottom. Groups reference declared `[module.<id>]` ids (checked by
/// [`validate_module_refs`]), so a typo is a config error instead of a
/// silently missing section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RailConfig {
    /// Rail width in px (reference: 60).
    pub width: u32,
    /// Sections top to bottom; empty = nothing configured yet.
    pub groups: Vec<RailGroup>,
    /// Theme icon name for the top logo slot (reference: 22px, its own
    /// `distributor-logo` fallback). Empty = slot hidden.
    pub logo: String,
    /// The dashboard button above the bottom cluster (opens the T6
    /// dashboard).
    pub dashboard: bool,
    /// The keyboard-layout chip's label (reference: the compositor's
    /// active code, e.g. `US`). Empty = chip hidden. Static until a
    /// later task feeds real layout state.
    pub layout_code: String,
    /// The reference's status pill. Only indicators backed by real shell
    /// state render (today: the volume); nothing is invented.
    pub status: bool,
    /// The bottom session/power button (opens the T7 session panel).
    pub power: bool,
    /// The settings gear (F17 T2): opens the settings panel from the
    /// desktop so the style switch works in both directions. On by
    /// default — a desktop without it would make the switch one-way.
    pub settings: bool,
    /// The clock block's date lines under the stacked digits (the
    /// reference clock's `showDate`, default off).
    pub show_date: bool,
    /// Empty-workspace placeholder dots: the pill renders at least this
    /// many slots, extra ones as faint dots (reference clamps to 5,
    /// at most 10).
    pub min_workspaces: u32,
}

impl Default for RailConfig {
    fn default() -> Self {
        Self {
            width: 60,
            groups: Vec::new(),
            logo: String::new(),
            dashboard: false,
            layout_code: String::new(),
            status: false,
            power: false,
            settings: true,
            show_date: false,
            min_workspaces: 0,
        }
    }
}

/// One `[[desktop.rail.group]]`: a named, ordered set of module ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RailGroup {
    /// Section label; unique within the rail.
    pub name: String,
    /// Declared module ids this section composes, in order.
    pub modules: Vec<String>,
}

/// `[desktop.frame]`: the paper frame and the two corner radii.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameConfig {
    /// Frame thickness in px around every screen edge (reference: 6).
    pub border: u32,
    /// The wallpaper window's corner radius in px (reference: 12).
    pub screen_radius: u32,
    /// Drawer corners and their concave fillets in px (reference: 25).
    pub drawer_radius: u32,
}

impl Default for FrameConfig {
    fn default() -> Self {
        Self { border: 6, screen_radius: 12, drawer_radius: 25 }
    }
}

/// `[desktop.motion]`: transition durations in ms. The defaults follow the
/// reference curves: a long, soft open landing, a quick close exit, and a
/// short hover-off grace before a peeked drawer closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MotionConfig {
    pub open_ms: u32,
    pub close_ms: u32,
    pub leave_ms: u32,
}

impl Default for MotionConfig {
    fn default() -> Self {
        Self { open_ms: 420, close_ms: 240, leave_ms: 220 }
    }
}

/// `[desktop.fonts]`: the desktop's font pairing with a fallback family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontConfig {
    /// Text and UI faces (reference: Rubik).
    pub sans: String,
    /// Monospaced faces such as the rail clock (reference: Cascadia Code).
    pub mono: String,
    /// Family used when a configured one is missing on the system.
    pub fallback: String,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            sans: "Rubik".to_string(),
            mono: "Cascadia Code".to_string(),
            fallback: "Noto Sans".to_string(),
        }
    }
}

/// `[desktop.launcher]`: the bottom launcher's knobs (F16 T5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LauncherConfig {
    /// The folder the `>wallpaper` carousel scans; `None` (or empty)
    /// keeps the default — `~/oh-shell/wallpapers` (S26), falling back to
    /// `~/Pictures/Wallpapers` only while the new folder holds no image
    /// (an explicitly configured dir never falls back). `~/` expands.
    pub wallpapers_dir: Option<String>,
}

// ---------------------------------------------------------------------------
// TOML -> typed table (dispatched from `config::Document::parse`)
// ---------------------------------------------------------------------------

/// Parses the `[desktop]` table into [`DesktopConfig`].
pub(crate) fn parse_desktop_table(value: &toml::Value) -> Result<DesktopConfig, ConfigError> {
    let table = as_table(value, "desktop")?;
    let mut config = DesktopConfig::default();
    for (key, value) in table {
        let path = format!("desktop.{key}");
        match key.as_str() {
            "enabled" => config.enabled = flag(value, &path, "enabled")?,
            "hot_edges" => config.hot_edges = flag(value, &path, "hot_edges")?,
            "rail" => config.rail = parse_rail(value)?,
            "frame" => config.frame = parse_frame(value)?,
            "motion" => config.motion = parse_motion(value)?,
            "fonts" => config.fonts = parse_fonts(value)?,
            "launcher" => config.launcher = parse_launcher(value)?,
            other => {
                return Err(ConfigError::new(format!(
                    "unknown desktop key `{other}` \
                     (valid: enabled, hot_edges, rail, frame, motion, fonts, launcher)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(config)
}

fn parse_rail(value: &toml::Value) -> Result<RailConfig, ConfigError> {
    let table = as_table(value, "desktop.rail")?;
    let mut rail = RailConfig::default();
    for (key, value) in table {
        let path = format!("desktop.rail.{key}");
        match key.as_str() {
            "width" => {
                rail.width = bounded(value, &path, "width", RAIL_WIDTH_RANGE)?;
            }
            "group" => rail.groups = parse_groups(value)?,
            "logo" => rail.logo = optional_text(value, &path, "logo")?,
            "dashboard" => rail.dashboard = flag(value, &path, "dashboard")?,
            "layout_code" => rail.layout_code = optional_text(value, &path, "layout_code")?,
            "status" => rail.status = flag(value, &path, "status")?,
            "power" => rail.power = flag(value, &path, "power")?,
            "settings" => rail.settings = flag(value, &path, "settings")?,
            "show_date" => rail.show_date = flag(value, &path, "show_date")?,
            "min_workspaces" => {
                rail.min_workspaces =
                    bounded(value, &path, "min_workspaces", WORKSPACE_SLOTS_RANGE)?;
            }
            other => {
                return Err(ConfigError::new(format!(
                    "unknown desktop.rail key `{other}` \
                     (valid: width, group, logo, dashboard, layout_code, status, power, settings, show_date, min_workspaces)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(rail)
}

fn parse_groups(value: &toml::Value) -> Result<Vec<RailGroup>, ConfigError> {
    let array = value.as_array().ok_or_else(|| {
        ConfigError::new(format!(
            "`desktop.rail.group` must be an array of tables, found {} \
             (write [[desktop.rail.group]])",
            value.type_str()
        ))
        .at_path("desktop.rail.group")
    })?;
    if array.len() > MAX_RAIL_GROUPS {
        return Err(ConfigError::new(format!(
            "`desktop.rail.group` accepts at most {MAX_RAIL_GROUPS} groups, found {}",
            array.len()
        ))
        .at_path("desktop.rail.group"));
    }
    let mut groups = Vec::new();
    for (index, value) in array.iter().enumerate() {
        let path = format!("desktop.rail.group.{index}");
        let table = as_table(value, &path)?;
        let (mut name, mut modules) = (None, None);
        for (key, value) in table {
            match key.as_str() {
                "name" => {
                    name = Some(bounded_text(
                        value,
                        &format!("{path}.name"),
                        "name",
                        GROUP_NAME_MAX_CHARS,
                    )?);
                }
                "modules" => {
                    modules = Some(text_list(
                        value,
                        &format!("{path}.modules"),
                        MAX_MODULES_PER_GROUP,
                    )?);
                }
                other => {
                    return Err(ConfigError::new(format!(
                        "unknown rail group key `{other}` (valid: name, modules)"
                    ))
                    .at_path(format!("{path}.{other}")));
                }
            }
        }
        let name = name.ok_or_else(|| {
            ConfigError::new("a rail group needs a `name`").at_path(format!("{path}.name"))
        })?;
        let modules = modules.ok_or_else(|| {
            ConfigError::new("a rail group needs `modules`").at_path(format!("{path}.modules"))
        })?;
        if modules.is_empty() {
            return Err(ConfigError::new(
                "a rail group needs at least one module",
            )
            .at_path(format!("{path}.modules")));
        }
        if groups.iter().any(|group: &RailGroup| group.name == name) {
            return Err(ConfigError::new(format!(
                "duplicate rail group name `{name}` (names must be unique)"
            ))
            .at_path(format!("{path}.name")));
        }
        groups.push(RailGroup { name, modules });
    }
    Ok(groups)
}

fn parse_frame(value: &toml::Value) -> Result<FrameConfig, ConfigError> {
    let table = as_table(value, "desktop.frame")?;
    let mut frame = FrameConfig::default();
    for (key, value) in table {
        let path = format!("desktop.frame.{key}");
        match key.as_str() {
            "border" => frame.border = bounded(value, &path, "border", FRAME_BORDER_RANGE)?,
            "screen_radius" => {
                frame.screen_radius =
                    bounded(value, &path, "screen_radius", SCREEN_RADIUS_RANGE)?;
            }
            "drawer_radius" => {
                frame.drawer_radius =
                    bounded(value, &path, "drawer_radius", DRAWER_RADIUS_RANGE)?;
            }
            other => {
                return Err(ConfigError::new(format!(
                    "unknown desktop.frame key `{other}` \
                     (valid: border, screen_radius, drawer_radius)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(frame)
}

fn parse_motion(value: &toml::Value) -> Result<MotionConfig, ConfigError> {
    let table = as_table(value, "desktop.motion")?;
    let mut motion = MotionConfig::default();
    for (key, value) in table {
        let path = format!("desktop.motion.{key}");
        match key.as_str() {
            "open_ms" => motion.open_ms = bounded(value, &path, "open_ms", MOTION_MS_RANGE)?,
            "close_ms" => {
                motion.close_ms = bounded(value, &path, "close_ms", MOTION_MS_RANGE)?;
            }
            "leave_ms" => motion.leave_ms = bounded(value, &path, "leave_ms", MOTION_MS_RANGE)?,
            other => {
                return Err(ConfigError::new(format!(
                    "unknown desktop.motion key `{other}` (valid: open_ms, close_ms, leave_ms)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(motion)
}

fn parse_fonts(value: &toml::Value) -> Result<FontConfig, ConfigError> {
    let table = as_table(value, "desktop.fonts")?;
    let mut fonts = FontConfig::default();
    for (key, value) in table {
        let path = format!("desktop.fonts.{key}");
        match key.as_str() {
            "sans" => fonts.sans = bounded_text(value, &path, "sans", FONT_NAME_MAX_CHARS)?,
            "mono" => fonts.mono = bounded_text(value, &path, "mono", FONT_NAME_MAX_CHARS)?,
            "fallback" => {
                fonts.fallback = bounded_text(value, &path, "fallback", FONT_NAME_MAX_CHARS)?;
            }
            other => {
                return Err(ConfigError::new(format!(
                    "unknown desktop.fonts key `{other}` (valid: sans, mono, fallback)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(fonts)
}

fn parse_launcher(value: &toml::Value) -> Result<LauncherConfig, ConfigError> {
    let table = as_table(value, "desktop.launcher")?;
    let mut launcher = LauncherConfig::default();
    for (key, value) in table {
        let path = format!("desktop.launcher.{key}");
        match key.as_str() {
            "wallpapers_dir" => {
                let text = value.as_str().ok_or_else(|| {
                    ConfigError::new(format!(
                        "`wallpapers_dir` must be a string, found {}",
                        value.type_str()
                    ))
                    .at_path(&path)
                })?;
                if text.chars().count() > WALLPAPERS_DIR_MAX_CHARS {
                    return Err(ConfigError::new(format!(
                        "`wallpapers_dir` accepts at most {WALLPAPERS_DIR_MAX_CHARS} characters"
                    ))
                    .at_path(&path));
                }
                launcher.wallpapers_dir = Some(text.to_string());
            }
            other => {
                return Err(ConfigError::new(format!(
                    "unknown desktop.launcher key `{other}` (valid: wallpapers_dir)"
                ))
                .at_path(path));
            }
        }
    }
    Ok(launcher)
}

/// Rail groups may only compose declared modules: the same contract as bar
/// slots, enforced where the whole document is known.
pub(crate) fn validate_module_refs(
    desktop: &DesktopConfig,
    modules: &BTreeMap<String, ModuleDecl>,
) -> Result<(), ConfigError> {
    for (index, group) in desktop.rail.groups.iter().enumerate() {
        for id in &group.modules {
            if !modules.contains_key(id) {
                let declared = if modules.is_empty() {
                    "none".to_string()
                } else {
                    modules.keys().cloned().collect::<Vec<_>>().join(", ")
                };
                return Err(ConfigError::new(format!(
                    "rail group `{}` references unknown module `{id}` \
                     (declared modules: {declared})",
                    group.name
                ))
                .at_path(format!("desktop.rail.group.{index}.modules")));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared scalar helpers (reuse the config error contract)
// ---------------------------------------------------------------------------

fn as_table<'a>(value: &'a toml::Value, path: &str) -> Result<&'a toml::Table, ConfigError> {
    value.as_table().ok_or_else(|| {
        ConfigError::new(format!("`{path}` must be a table, found {}", value.type_str()))
            .at_path(path)
    })
}

fn flag(value: &toml::Value, path: &str, name: &str) -> Result<bool, ConfigError> {
    value.as_bool().ok_or_else(|| {
        ConfigError::new(format!("`{name}` must be a boolean, found {}", value.type_str()))
            .at_path(path)
    })
}

/// An integer knob with inclusive bounds; the u32 conversion reuses the
/// config parser's `dimension` helper.
fn bounded(
    value: &toml::Value,
    path: &str,
    name: &str,
    (min, max): (u32, u32),
) -> Result<u32, ConfigError> {
    let number = crate::config::dimension(value, path, name)?;
    if number < min || number > max {
        return Err(ConfigError::new(format!(
            "`{name}` must be between {min} and {max}, found {number}"
        ))
        .at_path(path));
    }
    Ok(number)
}

fn bounded_text(
    value: &toml::Value,
    path: &str,
    name: &str,
    max_chars: usize,
) -> Result<String, ConfigError> {
    let text = value.as_str().ok_or_else(|| {
        ConfigError::new(format!("`{name}` must be a string, found {}", value.type_str()))
            .at_path(path)
    })?;
    if text.is_empty() || text.chars().count() > max_chars {
        return Err(ConfigError::new(format!(
            "`{name}` must be a non-empty string of at most {max_chars} characters"
        ))
        .at_path(path));
    }
    Ok(text.to_string())
}

/// A rail label where the empty string is the meaningful "slot hidden"
/// value; anything else goes through the bounded-text rules.
fn optional_text(
    value: &toml::Value,
    path: &str,
    name: &str,
) -> Result<String, ConfigError> {
    let text = value.as_str().ok_or_else(|| {
        ConfigError::new(format!("`{name}` must be a string, found {}", value.type_str()))
            .at_path(path)
    })?;
    if text.is_empty() {
        return Ok(String::new());
    }
    bounded_text(value, path, name, RAIL_TEXT_MAX_CHARS)
}

fn text_list(
    value: &toml::Value,
    path: &str,
    max_len: usize,
) -> Result<Vec<String>, ConfigError> {
    let array = value.as_array().ok_or_else(|| {
        ConfigError::new(format!("`{path}` must be an array of strings, found {}", value.type_str()))
            .at_path(path)
    })?;
    if array.len() > max_len {
        return Err(ConfigError::new(format!(
            "`{path}` accepts at most {max_len} entries, found {}",
            array.len()
        ))
        .at_path(path));
    }
    array
        .iter()
        .map(|value| {
            value.as_str().filter(|text| !text.is_empty()).map(str::to_string).ok_or_else(|| {
                ConfigError::new(format!(
                    "`{path}` entries must be non-empty strings, found {}",
                    value.type_str()
                ))
                .at_path(path)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> DesktopConfig {
        parse_desktop_table_of(src).expect("the desktop table parses")
    }

    #[test]
    fn defaults_mirror_the_reference_profile() {
        let config = DesktopConfig::default();
        assert!(!config.enabled, "absent [desktop] never enables the desktop");
        assert!(config.hot_edges);
        assert_eq!(config.rail.width, 60);
        assert!(config.rail.groups.is_empty());
        // Optional rail slots default off: absent keys never change the
        // rail's shape (T3 compatibility contract).
        assert_eq!(config.rail.logo, "");
        assert!(!config.rail.dashboard);
        assert_eq!(config.rail.layout_code, "");
        assert!(!config.rail.show_date, "the reference clock hides the date by default");
        assert!(!config.rail.status);
        assert!(!config.rail.power);
        assert_eq!(config.rail.min_workspaces, 0);
        assert_eq!(
            config.frame,
            FrameConfig { border: 6, screen_radius: 12, drawer_radius: 25 }
        );
        assert_eq!(
            config.motion,
            MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 }
        );
        assert_eq!(
            config.fonts,
            FontConfig {
                sans: "Rubik".to_string(),
                mono: "Cascadia Code".to_string(),
                fallback: "Noto Sans".to_string()
            }
        );
    }

    #[test]
    fn a_complete_table_round_trips_every_knob() {
        let src = "\
[desktop]
enabled = true
hot_edges = false
[desktop.rail]
width = 48
logo = \"distributor-logo-symbolic\"
dashboard = true
layout_code = \"us\"
show_date = true
status = true
power = true
min_workspaces = 5
[[desktop.rail.group]]
name = \"top\"
modules = [\"workspaces\"]
[[desktop.rail.group]]
name = \"clock\"
modules = [\"clock\"]
[desktop.frame]
border = 4
screen_radius = 8
drawer_radius = 20
[desktop.motion]
open_ms = 300
close_ms = 180
leave_ms = 150
[desktop.fonts]
sans = \"Inter\"
mono = \"JetBrains Mono\"
fallback = \"DejaVu Sans\"
[desktop.launcher]
wallpapers_dir = \"~/walls\"
";
        let config = parse(src);
        assert!(config.enabled);
        assert!(!config.hot_edges);
        assert_eq!(config.rail.width, 48);
        assert_eq!(config.rail.logo, "distributor-logo-symbolic");
        assert!(config.rail.dashboard);
        assert_eq!(config.rail.layout_code, "us");
        assert!(config.rail.show_date);
        assert!(config.rail.status);
        assert!(config.rail.power);
        assert_eq!(config.rail.min_workspaces, 5);
        assert_eq!(config.rail.groups.len(), 2);
        assert_eq!(config.rail.groups[0].name, "top");
        assert_eq!(config.rail.groups[0].modules, vec!["workspaces".to_string()]);
        assert_eq!(
            config.frame,
            FrameConfig { border: 4, screen_radius: 8, drawer_radius: 20 }
        );
        assert_eq!(
            config.motion,
            MotionConfig { open_ms: 300, close_ms: 180, leave_ms: 150 }
        );
        assert_eq!(config.fonts.sans, "Inter");
        assert_eq!(config.fonts.mono, "JetBrains Mono");
        assert_eq!(config.fonts.fallback, "DejaVu Sans");
        assert_eq!(
            config.launcher,
            LauncherConfig { wallpapers_dir: Some("~/walls".to_string()) }
        );
    }

    #[test]
    fn unknown_keys_are_rejected_in_every_table() {
        for src in [
            "[desktop]\nnope = true\n",
            "[desktop.rail]\nnope = true\n",
            "[desktop.frame]\nnope = true\n",
            "[desktop.motion]\nnope = true\n",
            "[desktop.fonts]\nnope = true\n",
            "[desktop.launcher]\nnope = true\n",
            "[desktop]\n[[desktop.rail.group]]\nname = \"a\"\nmodules = [\"b\"]\nnope = 1\n",
        ] {
            let err = parse_desktop_table_of(src).expect_err(src);
            assert!(
                err.problem.contains("unknown"),
                "expected an unknown-key error for {src:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn scalar_types_are_enforced() {
        for src in [
            "[desktop]\nenabled = 3\n",
            "[desktop]\nhot_edges = \"yes\"\n",
            "[desktop.rail]\nwidth = \"60\"\n",
            "[desktop.fonts]\nsans = \"\"\n",
        ] {
            parse_desktop_table_of(src).expect_err(src);
        }
        let long = "x".repeat(FONT_NAME_MAX_CHARS + 1);
        parse_desktop_table_of(&format!("[desktop.fonts]\nfallback = \"{long}\"\n"))
            .expect_err("oversized font name");
    }

    #[test]
    fn rail_groups_validate_shape_and_uniqueness() {
        let groups = |src: &str| {
            parse_desktop_table_of(src).map(|config| config.rail.groups)
        };
        // Missing fields.
        assert!(groups("[desktop]\n[[desktop.rail.group]]\nmodules = [\"a\"]\n").is_err());
        assert!(groups("[desktop]\n[[desktop.rail.group]]\nname = \"a\"\n").is_err());
        // Empty group name, duplicate names.
        assert!(groups("[desktop]\n[[desktop.rail.group]]\nname = \"\"\nmodules = [\"a\"]\n").is_err());
        assert!(groups(
            "[desktop]\n[[desktop.rail.group]]\nname = \"a\"\nmodules = [\"x\"]\n\
             [[desktop.rail.group]]\nname = \"a\"\nmodules = [\"y\"]\n"
        )
        .is_err());
        // Empty and non-string module entries.
        assert!(groups("[desktop]\n[[desktop.rail.group]]\nname = \"a\"\nmodules = []\n").is_err());
        assert!(groups("[desktop]\n[[desktop.rail.group]]\nname = \"a\"\nmodules = [\"x\", \"\"]\n").is_err());
        // Group and per-group caps.
        let many = (0..MAX_RAIL_GROUPS + 1)
            .map(|i| format!("[[desktop.rail.group]]\nname = \"g{i}\"\nmodules = [\"x\"]\n"))
            .collect::<String>();
        assert!(groups(&format!("[desktop]\n{many}")).is_err());
        let modules = (0..MAX_MODULES_PER_GROUP + 1)
            .map(|i| format!("\"m{i}\""))
            .collect::<Vec<_>>()
            .join(", ");
        assert!(groups(&format!(
            "[desktop]\n[[desktop.rail.group]]\nname = \"a\"\nmodules = [{modules}]\n"
        ))
        .is_err());
        // A valid pair still goes through.
        let ok = groups(
            "[desktop]\n[[desktop.rail.group]]\nname = \"a\"\nmodules = [\"x\"]\n\
             [[desktop.rail.group]]\nname = \"b\"\nmodules = [\"y\", \"z\"]\n",
        )
        .expect("valid groups");
        assert_eq!(ok.len(), 2);
    }

    #[test]
    fn optional_rail_slots_validate_their_values() {
        let rail = |src: &str| {
            parse_desktop_table_of(src).map(|config| config.rail)
        };
        // An empty icon/label is the explicit "slot hidden" value.
        let off = rail("[desktop.rail]\nlogo = \"\"\nlayout_code = \"\"\n").expect("empty = off");
        assert_eq!(off.logo, "");
        assert_eq!(off.layout_code, "");
        // Slot caps: workspaces pad at most 10 (the reference clamp).
        assert!(rail("[desktop.rail]\nmin_workspaces = 10\n").is_ok());
        assert!(rail("[desktop.rail]\nmin_workspaces = 11\n").is_err());
        assert!(rail("[desktop.rail]\nmin_workspaces = -1\n").is_err());
        // Icon names and layout labels are bounded text.
        let long = "x".repeat(RAIL_TEXT_MAX_CHARS + 1);
        assert!(rail(&format!("[desktop.rail]\nlogo = \"{long}\"\n")).is_err());
        assert!(rail(&format!("[desktop.rail]\nlayout_code = \"{long}\"\n")).is_err());
        // Non-boolean flags are rejected like every other table.
        assert!(rail("[desktop.rail]\ndashboard = \"yes\"\n").is_err());
        assert!(rail("[desktop.rail]\nstatus = 1\n").is_err());
    }

    #[test]
    fn module_refs_must_name_declared_modules() {
        let config = parse(
            "[desktop]\n[[desktop.rail.group]]\nname = \"top\"\nmodules = [\"clock\", \"ghost\"]\n",
        );
        let mut modules = BTreeMap::new();
        modules.insert(
            "clock".to_string(),
            ModuleDecl {
                id: "clock".to_string(),
                kind: crate::config::ModuleKind::Clock,
                params: BTreeMap::new(),
            },
        );
        let err = validate_module_refs(&config, &modules)
            .expect_err("an unknown rail module is a config error");
        assert!(err.problem.contains("ghost"), "{err:?}");
        assert_eq!(
            err.path.as_deref(),
            Some("desktop.rail.group.0.modules"),
            "{err:?}"
        );
        // Removing the ghost entry validates cleanly.
        let ok = parse("[desktop]\n[[desktop.rail.group]]\nname = \"top\"\nmodules = [\"clock\"]\n");
        validate_module_refs(&ok, &modules).expect("declared modules validate");
    }

    /// Parses a full test document (not just the table) so the `[desktop]`
    /// lookup path is exercised the way `Document::parse` does it.
    fn parse_desktop_table_of(src: &str) -> Result<DesktopConfig, ConfigError> {
        let table: toml::Table = src.parse().expect("test TOML parses");
        match table.get("desktop") {
            Some(value) => parse_desktop_table(value),
            None => panic!("test TOML must declare [desktop]: {src:?}"),
        }
    }

    // -- The settings gear knob (F17 T2) ------------------------------------

    #[test]
    fn the_rail_settings_gear_is_on_by_default_and_parses() {
        // Discoverable by default: any [desktop] profile the user enables
        // offers the gear, or the style switch would be one-way.
        let config = parse_desktop_table_of("[desktop]\nenabled = true\n").expect("parses");
        assert!(config.rail.settings, "the gear must be discoverable by default");

        let config = parse_desktop_table_of("[desktop.rail]\nsettings = false\n").expect("parses");
        assert!(!config.rail.settings);

        let config = parse_desktop_table_of("[desktop.rail]\nsettings = true\n").expect("parses");
        assert!(config.rail.settings);

        parse_desktop_table_of("[desktop.rail]\nsettings = \"yes\"\n").expect_err("bool enforced");
    }
}
