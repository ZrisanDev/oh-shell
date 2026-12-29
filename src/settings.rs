//! Settings panel model and comment-preserving config edits (F4, S2 + S6).
//!
//! Two halves:
//!
//! - [`settings_from_document`] is the typed read view the panel renders: the
//!   toggles and sliders (four v1 sliders plus the F14 T2 shape/spacing/
//!   typography trio) with the same defaults the config model uses when a
//!   key is absent.
//! - [`set_bool`], [`set_number`] and [`apply_theme`] are round-trip edits over
//!   the RAW TOML text using `toml_edit`: only the edited values change, so
//!   every comment and every other formatting detail survives (S2 never
//!   rewrites the file wholesale). The panel writes the file and the existing
//!   live-reload (F3) applies it.
//!
//! The op surface is deliberately narrow: only the panel controls are
//! accepted, so a buggy UI cannot rewrite arbitrary config keys.

use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::config::{Color, Document, Value};
use toml_edit::{DocumentMut, Item, Table};

/// The shipped Caelestia Ink preset (F17 T2): one source of truth for the
/// `[desktop]` section the "Estilo" writer splices into a config that has
/// no `[desktop]` table. Slicing the real preset file keeps the injected
/// layout the same one `OH_SHELL_CONFIG` users get — rail groups included.
const CAELESTIA_INK_PRESET: &str = include_str!("caelestia_ink.toml");

/// `[module.tray] menu` default: right-click opens the item's DBusMenu popup.
pub const DEFAULT_TRAY_MENU: bool = true;
/// `[module.tray] icon_size` default, matching the embedded default config.
pub const DEFAULT_TRAY_ICON_SIZE: f64 = 18.0;
/// `[tokens] font_size` default, matching the embedded default config.
pub const DEFAULT_FONT_SIZE: f64 = 12.0;
/// `[tokens] pill_radius` default (F14 T2): the island pill's corner radius.
pub const DEFAULT_PILL_RADIUS: f64 = 15.0;
/// `[tokens] chip_gap` default (F14 T2): spacing between workspace chips.
pub const DEFAULT_CHIP_GAP: f64 = 4.0;
/// `[tokens] line_height` default (F14 T2): text line box of the bar labels.
pub const DEFAULT_LINE_HEIGHT: f64 = 16.0;

/// The panel controls (S6 + F14 T2): toggles and numeric sliders.
///
/// No free color picker, no module add/remove and no per-slot layout editing:
/// the panel only exposes what this struct carries.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingsState {
    pub notifications_enabled: bool,
    pub tray_menu: bool,
    /// `[behavior] workspace_click_switch` (F7 S2): chips switch on click.
    pub workspace_click_switch: bool,
    /// `[module.focused_app] show_title` (F7): page title vs icon-only.
    pub show_title: bool,
    pub bar_height: f64,
    pub tray_icon_size: f64,
    pub font_size: f64,
    /// `[tokens] pill_radius` (F14 T2): island corner rounding (shape).
    pub pill_radius: f64,
    /// `[tokens] chip_gap` (F14 T2): workspace chip spacing.
    pub chip_gap: f64,
    /// `[tokens] line_height` (F14 T2): bar text line box (typography).
    pub line_height: f64,
    pub bar_gap: f64,
    /// `[desktop] enabled` (F17 T2): the framed Caelestia desktop vs the
    /// classic bar — the "Estilo" selector's read view.
    pub desktop_enabled: bool,
    /// `[dashboard] bongo_cat` (F17 T12): the media card's bongo cat.
    pub bongo_cat: bool,
}

impl Default for SettingsState {
    fn default() -> Self {
        // Reuse the read view so the empty-document defaults have one source.
        settings_from_document(&Document::default())
    }
}

/// Typed read view over a parsed [`Document`].
///
/// `[bar] height`/`gap` and `[notifications] enabled` come from the model's
/// own defaults; `[module.tray] menu`/`icon_size` and the `[tokens]`
/// typography/geometry numbers are free-form parameters, so their absent-key
/// defaults mirror the embedded `default_config.toml`.
pub fn settings_from_document(document: &Document) -> SettingsState {
    let context = document.eval_context().ok();
    let eval = |expr: &crate::config::Expr| -> Option<Value> {
        context.as_ref().and_then(|ctx| ctx.eval(expr).ok())
    };
    let param = |module: &str, key: &str| -> Option<Value> {
        let expr = document.modules.get(module)?.params.get(key)?;
        eval(expr)
    };
    let bool_param = |module: &str, key: &str, default: bool| match param(module, key) {
        Some(Value::Bool(flag)) => flag,
        _ => default,
    };
    let number_param = |module: &str, key: &str, default: f64| match param(module, key) {
        Some(Value::Num(number)) => number,
        _ => default,
    };
    // One shared `[tokens]` reader: a declared token evaluates through the
    // same context the theme uses, an absent key falls back to the default.
    let token_number = |key: &str, default: f64| match document.tokens.get(key) {
        Some(expr) => match eval(expr) {
            Some(Value::Num(number)) => number,
            _ => default,
        },
        None => default,
    };
    SettingsState {
        notifications_enabled: document.notifications.enabled,
        tray_menu: bool_param("tray", "menu", DEFAULT_TRAY_MENU),
        workspace_click_switch: document.behavior.workspace_click_switch,
        show_title: bool_param("focused_app", "show_title", false),
        bar_height: f64::from(document.bar.height),
        tray_icon_size: number_param("tray", "icon_size", DEFAULT_TRAY_ICON_SIZE),
        font_size: token_number("font_size", DEFAULT_FONT_SIZE),
        pill_radius: token_number("pill_radius", DEFAULT_PILL_RADIUS),
        chip_gap: token_number("chip_gap", DEFAULT_CHIP_GAP),
        line_height: token_number("line_height", DEFAULT_LINE_HEIGHT),
        bar_gap: f64::from(document.bar.gap),
        desktop_enabled: document.desktop.enabled,
        bongo_cat: document.dashboard.bongo_cat,
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a settings edit was rejected. Every failure is an error, never a panic
/// and never a partial rewrite: the ops return the original text untouched on
/// error.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsError {
    /// The text is not valid TOML.
    InvalidToml(String),
    /// The table is not part of the v1 control surface.
    UnknownTable { table: String, valid: String },
    /// The key is not a v1 control in that table.
    UnknownKey { table: String, key: String, valid: String },
    /// The dotted path exists but is not a table.
    NotATable { path: String },
    /// A slider value that TOML cannot represent (NaN or infinite).
    InvalidNumber(f64),
    /// `apply_theme` was given a token that is not one of the theme colors.
    UnknownColorToken { name: String, valid: String },
    /// `apply_theme` was given a value that is not a hex color.
    InvalidColor { name: String, value: String, problem: String },
}

/// Result of a settings edit.
pub type Result<T> = std::result::Result<T, SettingsError>;

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToml(problem) => write!(f, "invalid TOML: {problem}"),
            Self::UnknownTable { table, valid } => {
                write!(f, "unknown settings table `{table}` (valid: {valid})")
            }
            Self::UnknownKey { table, key, valid } => {
                write!(f, "unknown settings key `{key}` in `{table}` (valid: {valid})")
            }
            Self::NotATable { path } => write!(f, "`{path}` is not a table"),
            Self::InvalidNumber(number) => {
                write!(f, "`{number}` is not a finite number")
            }
            Self::UnknownColorToken { name, valid } => {
                write!(f, "unknown theme color `{name}` (valid: {valid})")
            }
            Self::InvalidColor { name, value, problem } => {
                write!(f, "`{value}` is not a valid color for `{name}`: {problem}")
            }
        }
    }
}

impl std::error::Error for SettingsError {}

// ---------------------------------------------------------------------------
// Round-trip edits
// ---------------------------------------------------------------------------

/// The v1 boolean controls: `[notifications] enabled`, `[module.tray] menu`
/// and `[behavior] workspace_click_switch` (F7).
const BOOL_CONTROLS: &[(&str, &str)] = &[
    ("notifications", "enabled"),
    ("module.tray", "menu"),
    ("behavior", "workspace_click_switch"),
    ("module.focused_app", "show_title"),
    ("dashboard", "bongo_cat"),
];

/// The v1 numeric controls: bar height/gap, tray icon size, font size and
/// the F14 T2 trio (pill radius, chip gap, line height).
const NUMBER_CONTROLS: &[(&str, &str)] = &[
    ("bar", "height"),
    ("bar", "gap"),
    ("module.tray", "icon_size"),
    ("tokens", "font_size"),
    ("tokens", "pill_radius"),
    ("tokens", "chip_gap"),
    ("tokens", "line_height"),
];

/// The tokens a theme preset swaps: the four core colors plus the F14
/// contrast trio (card surface, muted ink, on-accent content); everything
/// else in `[tokens]` (font, geometry, custom tokens) stays.
const THEME_COLORS: &[&str] = &["bg", "fg", "accent", "hover", "card", "muted", "on_accent"];

/// The full color surface the WRITER accepts: the gallery's seven plus
/// the declared desktop extras (T5) — the tokens the desktop renderers
/// actually read (theme.rs, rail, popouts, dashboard, controls). A
/// wallpaper-derived theme must be able to refresh every one of them,
/// so no preset color is left stale. Still colors only: the narrow
/// control surface stands (no geometry, no arbitrary keys).
const THEME_COLORS_FULL: &[&str] = &[
    "bg",
    "fg",
    "accent",
    "hover",
    "card",
    "muted",
    "on_accent",
    "urgent",
    "pill",
    "selected",
    "divider",
    "faint",
    "accent_deep",
    "blush",
    "track",
    "umber",
    "olive",
];

/// The gallery's seven: a wallpaper theme ALWAYS writes these.
const CORE_THEME_COLORS: &[&str] = &["bg", "fg", "accent", "hover", "card", "muted", "on_accent"];

/// Sets one v1 boolean control, preserving all comments and formatting.
///
/// A missing table is created with the config model's default shape.
pub fn set_bool(text: &str, table: &str, key: &str, value: bool) -> Result<String> {
    set_control(text, table, key, BOOL_CONTROLS, toml_edit::value(value))
}

/// The preset's `[desktop]` section: the shipped file sliced at its
/// `[desktop]` header, so the injected table IS the preset's real layout
/// (rail groups, frame, motion, fonts — and its comments).
fn preset_desktop_section() -> Result<&'static str> {
    const HEADER: &str = "\n[desktop]";
    CAELESTIA_INK_PRESET
        .rfind(HEADER)
        .map(|index| &CAELESTIA_INK_PRESET[index + 1..])
        .ok_or_else(|| SettingsError::InvalidToml("the shipped preset has no [desktop]".into()))
}

/// Flips `[desktop] enabled` — the "Estilo" selector's write half (F17
/// T2 S3): on = the Caelestia framed desktop, off = the classic bar.
///
/// - An existing `[desktop]` table is kept and ONLY `enabled` flips:
///   comments, rail groups and every other key survive untouched.
/// - Turning ON with no `[desktop]` table splices the shipped preset's
///   real `[desktop]` section (rail groups included) at the end of the
///   document, and declares any referenced rail module the config lacks
///   — otherwise validation would reject the candidate whole.
/// - Colors are never written: `[tokens]` stays the user's own.
/// - Turning OFF with no `[desktop]` table is a no-op (the desktop is
///   already off: `DesktopConfig::default` is disabled), so the text is
///   returned untouched.
pub fn set_desktop_enabled(text: &str, value: bool) -> Result<String> {
    let mut document = parse_document(text)?;
    match document.get_mut("desktop") {
        Some(Item::Table(table)) => {
            if !table.is_dotted() {
                // An implicit table (`[desktop.rail]` without a `[desktop]`
                // header) must gain its header, or the new key would render
                // under the previous section.
                table.set_implicit(false);
            }
            set_item(table, "enabled", toml_edit::value(value));
            Ok(document.to_string())
        }
        // An inline table is still an existing table: flip the key IN
        // PLACE (L8 S3 #6) — InlineTable::insert would drop and re-append
        // the key, reordering the table and losing its decor.
        Some(Item::Value(item)) => {
            let Some(inline) = item.as_inline_table_mut() else {
                return Err(SettingsError::NotATable { path: "desktop".to_string() });
            };
            match inline.get_mut("enabled") {
                Some(existing) => {
                    let decor = existing.decor().clone();
                    *existing = toml_edit::Value::from(value);
                    *existing.decor_mut() = decor;
                }
                None => {
                    inline.insert("enabled", toml_edit::Value::from(value));
                }
            }
            Ok(document.to_string())
        }
        Some(_) => Err(SettingsError::NotATable { path: "desktop".to_string() }),
        None if !value => Ok(document.to_string()),
        None => {
            declare_missing_rail_modules(&mut document)?;
            let section = preset_desktop_section()?;
            let preset = section
                .parse::<DocumentMut>()
                .map_err(|err: toml_edit::TomlError| SettingsError::InvalidToml(err.to_string()))?;
            let Some(Item::Table(mut table)) = preset.get("desktop").cloned() else {
                return Err(SettingsError::InvalidToml(
                    "the shipped preset's [desktop] is not a table".into(),
                ));
            };
            // Render AFTER every existing table: the preset lands as one
            // contiguous block at the end (its sub-tables travel with it),
            // and the edit stays deterministic for the round trip.
            table.set_position(Some(max_table_position(&document) + 1));
            // One newline before the header: the table's own decor renders
            // after the document's trailing trivia, so the user's last line
            // and the new section never fuse.
            table.decor_mut().set_prefix("\n");
            document.insert("desktop", Item::Table(table));
            Ok(document.to_string())
        }
    }
}

/// The highest render position among the document's tables (any depth):
/// appended tables are placed beyond it so they render last.
fn max_table_position(document: &DocumentMut) -> isize {
    fn walk_item(item: &Item, max: &mut isize) {
        if let Some(table) = item.as_table() {
            walk_table(table, max);
        }
        if let Some(tables) = item.as_array_of_tables() {
            for table in tables.iter() {
                walk_table(table, max);
            }
        }
    }
    fn walk_table(table: &Table, max: &mut isize) {
        *max = (*max).max(table.position().unwrap_or(0));
        for (_, child) in table.iter() {
            walk_item(child, max);
        }
    }
    let mut max: isize = 0;
    for (_, item) in document.iter() {
        walk_item(item, &mut max);
    }
    max
}

/// Declares every rail module the preset's groups reference that the
/// document lacks, typed after the preset's own `[module.<id>]` decls.
/// Without this the injected rail groups would reference undeclared ids
/// and validation would reject the whole candidate. A valid INLINE
/// `module = { ... }` map stays inline (L8 S3 #7): the new modules join
/// it as nested inline tables instead of forcing section headers.
fn declare_missing_rail_modules(document: &mut DocumentMut) -> Result<()> {
    // The groups live inside the [desktop] section; the module TYPES live
    // in the full preset, so the preset is consulted for both.
    let groups = CAELESTIA_INK_PRESET
        .parse::<DocumentMut>()
        .map_err(|err: toml_edit::TomlError| SettingsError::InvalidToml(err.to_string()))?;
    let referenced: Vec<String> = groups
        .get("desktop")
        .and_then(|item| item.get("rail"))
        .and_then(|item| item.get("group"))
        .and_then(|item| item.as_array_of_tables())
        .into_iter()
        .flatten()
        .filter_map(|group| group.get("modules"))
        .filter_map(|item| item.as_array())
        .flat_map(|array| array.iter())
        .filter_map(|value| value.as_str())
        .map(str::to_string)
        .collect();
    let mut needed: Vec<(String, String)> = Vec::new();
    for id in referenced {
        if document.get("module").is_some_and(|modules| modules.get(&id).is_some()) {
            continue;
        }
        if needed.iter().any(|(seen, _)| seen == &id) {
            continue;
        }
        let Some(kind) = groups
            .get("module")
            .and_then(|modules| modules.get(&id))
            .and_then(|module| module.get("type"))
            .and_then(|item| item.as_str())
        else {
            // A group id the preset itself does not declare: validation
            // rejects the candidate loudly instead of guessing a type.
            continue;
        };
        needed.push((id, kind.to_string()));
    }
    if needed.is_empty() {
        return Ok(());
    }
    match document.get_mut("module") {
        Some(Item::Value(item)) => {
            let Some(inline) = item.as_inline_table_mut() else {
                return Err(SettingsError::NotATable { path: "module".to_string() });
            };
            for (id, kind) in needed {
                if inline.contains_key(&id) {
                    continue;
                }
                let mut entry = toml_edit::InlineTable::new();
                entry.insert("type", toml_edit::Value::from(kind));
                inline.insert(&id, toml_edit::Value::InlineTable(entry));
            }
            Ok(())
        }
        // A sectioned table (or an absent one that table_mut creates):
        // standard [module.<id>] sections, implicit intermediates.
        _ => {
            for (id, kind) in needed {
                let leaf = table_mut(document, &format!("module.{id}"))?;
                leaf.decor_mut().set_prefix("\n");
                set_item(leaf, "type", toml_edit::value(kind));
            }
            Ok(())
        }
    }
}

/// Sets one v1 numeric control, preserving all comments and formatting.
///
/// Whole numbers are written as TOML integers: `[bar] height`/`gap` are parsed
/// as integers and the default config writes `font_size = 12`, not `12.0`.
pub fn set_number(text: &str, table: &str, key: &str, value: f64) -> Result<String> {
    let item = number_item(value)?;
    set_control(text, table, key, NUMBER_CONTROLS, item)
}

/// Flips `[output."NAME"] enabled` for a per-output bar toggle (F6),
/// creating the table at the end of the document when absent. Comments and
/// formatting elsewhere survive (toml_edit round-trip).
pub fn set_output_enabled(text: &str, name: &str, value: bool) -> Result<String> {
    if name.is_empty() {
        return Err(SettingsError::InvalidToml("output name is empty".into()));
    }
    let mut doc = parse_document(text)?;
    // Explicit Table (not index-auto-creation, which renders an inline
    // `output = {...}` at the TOP of the file): standard [output."NAME"]
    // sections appended at the end, comments untouched.
    let output = doc
        .entry("output")
        .or_insert(Item::Table(Table::new()));
    if !output.is_table() {
        *output = Item::Table(Table::new());
    }
    let table = output.as_table_mut().expect("just ensured a table");
    if !table.contains_key(name) || table[name].as_table().is_none() {
        // Explicit Table: renders as an [output.NAME] header, not an inline
        // value.
        let mut entry = Table::new();
        entry["enabled"] = toml_edit::value(value);
        table.insert(name, Item::Table(entry));
    } else {
        table[name]["enabled"] = toml_edit::value(value);
    }
    Ok(doc.to_string())
}

/// Replaces only the theme colors in `[tokens]` from a preset palette.
///
/// `color_tokens` is plain `(name, value)` data, so the caller's preset
/// source stays independent (the gallery hands over owned strings for its
/// derived contrast trio). Every other token (`font`, `font_size`,
/// geometry, custom tokens) and every comment is left exactly as it was.
pub fn apply_theme<T: AsRef<str>>(text: &str, color_tokens: &[(&str, T)]) -> Result<String> {
    apply_theme_over(text, color_tokens, THEME_COLORS)
}

/// T5 (S6): applies a wallpaper-derived palette through the SAME
/// comment-preserving writer the theme gallery uses. The gallery's seven
/// core colors always land; each extra desktop token lands ONLY when the
/// document already declares it — a config that never named `pill`
/// keeps falling back to the derived theme colors, so no keys are
/// injected and no preset color is left stale.
pub fn apply_wallpaper_theme(text: &str, palette: &[(String, String)]) -> Result<String> {
    let document = parse_document(text)?;
    let declared: Option<&Table> = document.get("tokens").and_then(|item| item.as_table());
    // A token's CURRENT value is evaluated before it may be replaced: an
    // extra token that is a number, a list or a non-color string can feed
    // other expressions (``x = "pill * 2"``), and retyping it to a hex
    // color would break the whole document's evaluation. The gallery's
    // seven core colors keep their documented always-write contract; only
    // the declared extras are guarded.
    let evaluated = crate::config::Document::parse(text)
        .ok()
        .and_then(|document| document.eval_context().ok());
    let safe_extra = |name: &str| -> bool {
        let Some(value) = evaluated.as_ref().and_then(|ctx| ctx.token(name)) else {
            return false;
        };
        value.as_color().is_some()
            || matches!(value, Value::Str(text) if Color::parse_hex(text).is_ok())
    };
    let wanted = |name: &str| {
        CORE_THEME_COLORS.contains(&name)
            || (declared.is_some_and(|tokens| tokens.contains_key(name)) && safe_extra(name))
    };
    let pairs: Vec<(&str, &String)> = palette
        .iter()
        .filter(|(name, _)| wanted(name))
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    apply_theme_over(text, &pairs, THEME_COLORS_FULL)
}

fn apply_theme_over<T: AsRef<str>>(
    text: &str,
    color_tokens: &[(&str, T)],
    valid: &[&str],
) -> Result<String> {
    for &(name, ref value) in color_tokens {
        if !valid.contains(&name) {
            return Err(SettingsError::UnknownColorToken {
                name: name.to_string(),
                valid: valid.join(", "),
            });
        }
        Color::parse_hex(value.as_ref()).map_err(|problem| SettingsError::InvalidColor {
            name: name.to_string(),
            value: value.as_ref().to_string(),
            problem,
        })?;
    }
    let mut document = parse_document(text)?;
    let tokens = table_mut(&mut document, "tokens")?;
    for &(name, ref value) in color_tokens {
        set_item(tokens, name, toml_edit::value(value.as_ref()));
    }
    Ok(document.to_string())
}

// ---------------------------------------------------------------------------
// Atomic file replacement (F16 T5)
// ---------------------------------------------------------------------------

/// Why a config edit was not committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// The filesystem refused the read or the replacement.
    Io(String),
    /// The edited candidate does not evaluate: the file is untouched.
    Rejected(String),
    /// Somebody else changed the file between our read and our rename.
    ConcurrentEdit,
    /// A newer user intent arrived before the replacement: leave the file.
    Superseded,
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(problem) => write!(f, "cannot write the config: {problem}"),
            Self::Rejected(problem) => write!(f, "the edited config does not evaluate: {problem}"),
            Self::ConcurrentEdit => {
                write!(f, "the config changed on disk while editing; keeping the external edit")
            }
            Self::Superseded => write!(f, "a newer edit superseded this one; keeping the file"),
        }
    }
}

impl std::error::Error for WriteError {}

/// One counter for unique same-directory temp names across threads.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The one in-process writer lock: every read-compare-rename sequence that
/// touches a config file holds it, so two writers in this process can never
/// interleave between the compare and the rename (an external editor in that
/// window is the accepted residual). A poisoned lock is still a valid lock:
/// the file on disk is always the source of truth, so it is reused.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn lock_writers() -> std::sync::MutexGuard<'static, ()> {
    WRITE_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Replaces `path` atomically: a same-directory temp file, then a rename.
///
/// The final target is resolved through symlinks, so a symlinked config is
/// updated in place (the link survives) exactly like an editor would expect.
/// An existing target's permissions are copied onto the replacement; a new
/// one keeps the process umask's default.
pub fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let _writers = lock_writers();
    let target = resolve_write_target(path)?;
    write_atomic_to(&target, contents, || Ok(()))
        .map_err(|err| match err {
            WriteError::Io(problem) => std::io::Error::other(problem),
            other => std::io::Error::other(other.to_string()),
        })
}

/// Reads, edits, validates and atomically replaces a config file.
///
/// `edit` sees the current text (the embedded default when the file does
/// not exist yet), `validate` must fully evaluate the candidate BEFORE it
/// can replace anything, and `commit` is asked again immediately before
/// the rename so a newer user intent can still win. The file is re-read
/// right before the rename too: an external edit made meanwhile is never
/// silently overwritten.
///
/// Returns whether the file changed (`false` = the edit was a no-op).
pub fn write_config_file<E, V, C>(
    path: &Path,
    edit: E,
    validate: V,
    mut commit: C,
) -> std::result::Result<bool, WriteError>
where
    E: FnOnce(&str) -> std::result::Result<String, String>,
    V: FnOnce(&str) -> std::result::Result<(), String>,
    C: FnMut() -> bool,
{
    // Hold the one writer lock across read, edit, validate, compare and
    // rename: in-process writers serialize; only an external editor can
    // still slip into the final compare/rename window (accepted residual).
    let _writers = lock_writers();
    let target = resolve_write_target(path).map_err(|err| WriteError::Io(err.to_string()))?;
    let existing = match std::fs::read_to_string(&target) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(WriteError::Io(format!("{}: {err}", target.display()))),
    };
    let base = existing
        .clone()
        .unwrap_or_else(|| crate::theme::DEFAULT_CONFIG.to_string());
    let edited = edit(&base).map_err(WriteError::Rejected)?;
    // Validate BEFORE the no-op return: the validator is also the producer of
    // the evaluated config the shell applies, so a successful write always
    // hands its result over, even when nothing is renamed.
    validate(&edited).map_err(WriteError::Rejected)?;
    if existing.as_deref() == Some(edited.as_str()) {
        return Ok(false);
    }
    if !commit() {
        return Err(WriteError::Superseded);
    }
    if let Some(parent) = target.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|err| WriteError::Io(err.to_string()))?;
    }
    let expected = existing.clone();
    let check_target = target.clone();
    write_atomic_to(&target, edited.as_bytes(), move || {
        if !commit() {
            return Err(WriteError::Superseded);
        }
        let now = std::fs::read_to_string(&check_target);
        match (&expected, now) {
            (Some(old), Ok(current)) if current == *old => Ok(()),
            (None, Err(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(WriteError::ConcurrentEdit),
        }
    })?;
    Ok(true)
}

/// Follows a chain of symlinks to the path that actually holds the bytes:
/// replacing the link itself would detach the user's config. The watcher
/// resolves through the same rule, so both halves agree on the real file.
pub(crate) fn resolve_write_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = std::fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "too many symlink levels",
    ))
}

/// The actual replacement: temp file in the target's directory, checked,
/// then renamed over the target. `check` runs after the temp is complete
/// and before the rename; an error removes the temp and keeps the target.
fn write_atomic_to<F>(
    target: &Path,
    contents: &[u8],
    mut check: F,
) -> std::result::Result<(), WriteError>
where
    F: FnMut() -> std::result::Result<(), WriteError>,
{
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let permissions = std::fs::metadata(target).ok().map(|meta| meta.permissions());
    let file_name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let (temp, mut file) = loop {
        let ticket = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".{file_name}.tmp.{}.{ticket}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(WriteError::Io(err.to_string())),
        }
    };
    let written = (|| -> std::result::Result<(), WriteError> {
        file.write_all(contents).map_err(|err| WriteError::Io(err.to_string()))?;
        file.flush().map_err(|err| WriteError::Io(err.to_string()))?;
        file.sync_all().map_err(|err| WriteError::Io(err.to_string()))?;
        drop(file);
        if let Some(permissions) = permissions {
            std::fs::set_permissions(&temp, permissions)
                .map_err(|err| WriteError::Io(err.to_string()))?;
        }
        check()?;
        std::fs::rename(&temp, target).map_err(|err| WriteError::Io(err.to_string()))?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

fn set_control(
    text: &str,
    table: &str,
    key: &str,
    controls: &[(&str, &str)],
    item: Item,
) -> Result<String> {
    validate_control(table, key, controls)?;
    let mut document = parse_document(text)?;
    let target = table_mut(&mut document, table)?;
    set_item(target, key, item);
    Ok(document.to_string())
}

fn parse_document(text: &str) -> Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|err: toml_edit::TomlError| SettingsError::InvalidToml(err.to_string()))
}

fn validate_control(table: &str, key: &str, controls: &[(&str, &str)]) -> Result<()> {
    let mut tables: Vec<&str> = Vec::new();
    for &(known, _) in controls {
        if !tables.contains(&known) {
            tables.push(known);
        }
    }
    if !tables.contains(&table) {
        return Err(SettingsError::UnknownTable {
            table: table.to_string(),
            valid: tables.join(", "),
        });
    }
    let keys: Vec<&str> = controls
        .iter()
        .filter(|(known, _)| *known == table)
        .map(|(_, key)| *key)
        .collect();
    if !keys.contains(&key) {
        return Err(SettingsError::UnknownKey {
            table: table.to_string(),
            key: key.to_string(),
            valid: keys.join(", "),
        });
    }
    Ok(())
}

fn number_item(value: f64) -> Result<Item> {
    if !value.is_finite() {
        return Err(SettingsError::InvalidNumber(value));
    }
    Ok(if value.fract() == 0.0 && value.abs() < 9.0e15 {
        toml_edit::value(value as i64)
    } else {
        toml_edit::value(value)
    })
}

/// Walks (and creates) a dotted table path, e.g. `module.tray`.
fn table_mut<'a>(document: &'a mut DocumentMut, path: &str) -> Result<&'a mut Table> {
    let segments: Vec<&str> = path.split('.').collect();
    let mut table: &mut Table = document;
    let mut walked = String::new();
    for (index, segment) in segments.iter().enumerate() {
        if !walked.is_empty() {
            walked.push('.');
        }
        walked.push_str(segment);
        if !table.contains_key(segment) {
            let mut fresh = Table::new();
            // Only the leaf gets a header; intermediates stay implicit so
            // creating `[module.tray]` does not print a stray `[module]`.
            fresh.set_implicit(index + 1 != segments.len());
            table.insert(segment, Item::Table(fresh));
        }
        let item = table.get_mut(segment).expect("table was just inserted");
        table = match item.as_table_mut() {
            Some(next) => next,
            None => return Err(SettingsError::NotATable { path: walked }),
        };
    }
    Ok(table)
}

/// Replaces one item in place, keeping the old value's decor.
///
/// A value's decor carries the space before it and any trailing `# comment`;
/// the key's decor carries comments on the lines above. Replacing through
/// `Table::get_mut` keeps the key untouched, and copying the value decor keeps
/// inline comments attached to the edited line.
fn set_item(table: &mut Table, key: &str, mut item: Item) {
    match table.get_mut(key) {
        Some(existing) => {
            if let (Some(old), Some(new)) = (existing.as_value(), item.as_value_mut()) {
                *new.decor_mut() = old.decor().clone();
            }
            *existing = item;
        }
        None => {
            table.insert(key, item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Color, Expr, Lit};

    /// A user config with comments everywhere a panel edit could destroy them.
    const USER_CONFIG: &str = r##"# oh-shell user config
# keep this header

[tokens]
bg = "#1a1b26" # background
fg = "#c0caf5"
accent = "#7aa2f7"
hover = "#2f334d"
font = "Noto Sans" # font family
font_size = 12
pill_radius = 15

[module.tray]
type = "tray"
icon_size = 18 # tray icon px
menu = true # right-click menu

[bar]
height = 40 # bar height
gap = 10

[notifications]
enabled = false # daemon off
"##;

    /// Asserts exactly the lines starting with `keys` changed, and nothing else.
    fn assert_only_lines_changed(before: &str, after: &str, keys: &[&str]) {
        let before: Vec<&str> = before.lines().collect();
        let after: Vec<&str> = after.lines().collect();
        assert_eq!(
            before.len(),
            after.len(),
            "editing must not add or drop lines:\n{}",
            after.join("\n")
        );
        let mut changed = Vec::new();
        for (old, new) in before.iter().zip(&after) {
            if old == new {
                continue;
            }
            let key = keys
                .iter()
                .find(|key| old.trim_start().starts_with(&format!("{key} =")));
            assert!(key.is_some(), "unexpected line changed: {old:?} -> {new:?}");
            changed.push(key.expect("checked").to_string());
        }
        let mut expected: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        changed.sort();
        expected.sort();
        assert_eq!(changed, expected);
    }

    fn parse(text: &str) -> Document {
        Document::parse(text).unwrap_or_else(|err| panic!("expected valid config, got: {err}"))
    }

    // -- Read view (S6) -----------------------------------------------------

    #[test]
    fn read_view_exposes_the_v1_controls() {
        let state = settings_from_document(&parse(USER_CONFIG));
        assert_eq!(
            state,
            SettingsState {
                notifications_enabled: false,
                tray_menu: true,
                workspace_click_switch: true,
                show_title: false,
                bar_height: 40.0,
                tray_icon_size: 18.0,
                font_size: 12.0,
                pill_radius: 15.0,
                chip_gap: 4.0,
                line_height: 16.0,
                bar_gap: 10.0,
                desktop_enabled: false,
                bongo_cat: true,
            }
        );
    }

    #[test]
    fn read_view_uses_model_defaults_for_missing_keys() {
        let state = settings_from_document(&parse(""));
        assert_eq!(state, SettingsState::default());
        assert!(!state.notifications_enabled);
        assert!(state.tray_menu);
        assert_eq!((state.bar_height, state.bar_gap), (40.0, 10.0));
        assert_eq!((state.tray_icon_size, state.font_size), (18.0, 12.0));
    }

    #[test]
    fn read_view_carries_shape_spacing_and_typography() {
        // Declared token wins; the other two fall back to the embedded
        // default config's values (pill_radius = 15, chip_gap = 4,
        // line_height = 16).
        let state = settings_from_document(&parse(USER_CONFIG));
        assert_eq!(state.pill_radius, 15.0, "declared pill_radius reads through");
        assert_eq!(state.chip_gap, 4.0);
        assert_eq!(state.line_height, 16.0);

        // Defaults: absent tokens resolve exactly like the theme does.
        let state = settings_from_document(&parse(""));
        assert_eq!((state.pill_radius, state.chip_gap, state.line_height), (15.0, 4.0, 16.0));

        // A user override reads through for every key.
        let text = "[tokens]\npill_radius = 6\nchip_gap = 9\nline_height = 20\n";
        let state = settings_from_document(&parse(text));
        assert_eq!((state.pill_radius, state.chip_gap, state.line_height), (6.0, 9.0, 20.0));
    }

    // -- Round-trip edits (S2) ---------------------------------------------

    #[test]
    fn set_output_enabled_creates_table_and_keeps_comments() {
        let src = "# my config\n[bar]\nheight = 39\n";
        let out = set_output_enabled(src, "HDMI-A-2", false).expect("valid");
        let doc = crate::config::Document::parse(&out).expect("parses");
        assert!(!doc.outputs["HDMI-A-2"].enabled);
        assert!(out.contains("# my config"));
        // Renders as a standard section appended at the end, never an
        // inline table injected at the top of the file (the user's first
        // line must survive verbatim).
        assert!(out.contains("[output.\"HDMI-A-2\"") || out.contains("[output.HDMI-A-2]"));
        assert!(!out.starts_with("output = {"));
        // Flipping an existing entry edits it in place.
        let out = set_output_enabled(&out, "HDMI-A-2", true).expect("valid");
        let doc = crate::config::Document::parse(&out).expect("parses");
        assert!(doc.outputs["HDMI-A-2"].enabled);
    }

    #[test]
    fn set_bool_edits_a_toggle_and_keeps_comments() {
        let out = set_bool(USER_CONFIG, "notifications", "enabled", true).expect("edit applies");
        assert!(out.contains("enabled = true # daemon off"));
        assert_only_lines_changed(USER_CONFIG, &out, &["enabled"]);
        assert!(parse(&out).notifications.enabled);

        let out = set_bool(USER_CONFIG, "module.tray", "menu", false).expect("edit applies");
        assert!(out.contains("menu = false # right-click menu"));
        assert_only_lines_changed(USER_CONFIG, &out, &["menu"]);
        assert!(!settings_from_document(&parse(&out)).tray_menu);
    }

    #[test]
    fn set_bool_writes_click_switch_and_document_reads_it() {
        // Absent table: the edit creates [behavior] with the key.
        let text = "# my config\n[bar]\nheight = 40\n";
        let out =
            set_bool(text, "behavior", "workspace_click_switch", false).expect("edit applies");
        assert!(out.contains("workspace_click_switch = false"));
        let doc = parse(&out);
        assert!(!doc.behavior.workspace_click_switch);
        assert!(!settings_from_document(&doc).workspace_click_switch);

        // Flipping back preserves the pre-existing content.
        let again =
            set_bool(&out, "behavior", "workspace_click_switch", true).expect("edit applies");
        assert!(again.contains("workspace_click_switch = true"));
        assert!(again.contains("# my config"));
        assert!(settings_from_document(&parse(&again)).workspace_click_switch);

        // Defaults: absent key reads on (matches BehaviorConfig::default).
        let bare = parse("[bar]\nheight = 40\n");
        assert!(bare.behavior.workspace_click_switch);
        assert!(settings_from_document(&bare).workspace_click_switch);
    }

    #[test]
    fn set_bool_writes_show_title_and_document_reads_it() {
        // The panel's "Título de la página" toggle round-trips through
        // [module.focused_app] show_title.
        let text = "[module.focused_app]\ntype = \"focused_app\"\nhide_empty = true\n";
        let out = set_bool(text, "module.focused_app", "show_title", true).expect("edit applies");
        assert!(out.contains("show_title = true"));
        assert!(settings_from_document(&parse(&out)).show_title);
        // Default is off (icon-only island).
        assert!(!settings_from_document(&parse(text)).show_title);
        // Flipping back keeps the pre-existing lines untouched.
        let again =
            set_bool(&out, "module.focused_app", "show_title", false).expect("edit applies");
        assert!(again.contains("hide_empty = true"));
        assert!(!settings_from_document(&parse(&again)).show_title);
    }

    #[test]
    fn set_bool_writes_the_bongo_cat_toggle_and_document_reads_it() {
        // The panel's "Gato bongo" toggle round-trips through
        // [dashboard] bongo_cat; comments survive the edit.
        let text = "# mi config\n[bar]\nheight = 40\n";
        let out = set_bool(text, "dashboard", "bongo_cat", false).expect("edit applies");
        assert!(out.contains("bongo_cat = false"));
        assert!(out.contains("# mi config"));
        assert!(!settings_from_document(&parse(&out)).bongo_cat);
        let again = set_bool(&out, "dashboard", "bongo_cat", true).expect("edit applies");
        assert!(settings_from_document(&parse(&again)).bongo_cat);
        // Absent table reads on (matches DashboardConfig::default).
        assert!(settings_from_document(&parse(text)).bongo_cat);
    }

    #[test]
    fn set_number_edits_each_slider() {
        let out = set_number(USER_CONFIG, "bar", "height", 44.0).expect("edit applies");
        assert!(out.contains("height = 44 # bar height"));
        assert_only_lines_changed(USER_CONFIG, &out, &["height"]);
        assert_eq!(parse(&out).bar.height, 44);

        let out = set_number(USER_CONFIG, "bar", "gap", 8.0).expect("edit applies");
        assert_only_lines_changed(USER_CONFIG, &out, &["gap"]);
        assert_eq!(parse(&out).bar.gap, 8);

        let out = set_number(USER_CONFIG, "module.tray", "icon_size", 20.0).expect("edit applies");
        assert!(out.contains("icon_size = 20 # tray icon px"));
        assert_only_lines_changed(USER_CONFIG, &out, &["icon_size"]);

        let out = set_number(USER_CONFIG, "tokens", "font_size", 14.0).expect("edit applies");
        assert_only_lines_changed(USER_CONFIG, &out, &["font_size"]);
        assert_eq!(parse(&out).tokens["font_size"], Expr::Lit(Lit::Num(14.0)));
    }

    #[test]
    fn set_number_edits_shape_spacing_and_typography() {
        // F14 T2: the three new sliders write the same `[tokens]` keys the
        // theme reads, with the same comment-preserving round trip.
        let out = set_number(USER_CONFIG, "tokens", "pill_radius", 10.0).expect("edit applies");
        assert!(out.contains("pill_radius = 10"));
        assert_only_lines_changed(USER_CONFIG, &out, &["pill_radius"]);

        // Absent keys are created inside the existing [tokens] table.
        let out = set_number(&out, "tokens", "chip_gap", 8.0).expect("edit applies");
        assert!(out.contains("chip_gap = 8"));
        let document = parse(&out);
        assert_eq!(document.tokens["chip_gap"], Expr::Lit(Lit::Num(8.0)));

        let out = set_number(&out, "tokens", "line_height", 18.0).expect("edit applies");
        assert!(out.contains("line_height = 18"));
        let document = parse(&out);
        assert_eq!(document.tokens["line_height"], Expr::Lit(Lit::Num(18.0)));
        assert_eq!(document.tokens["pill_radius"], Expr::Lit(Lit::Num(10.0)));
        assert!(out.contains("font_size = 12"), "typography edit must not touch font_size");

        // Round trip: the read view reflects every written value.
        let state = settings_from_document(&document);
        assert_eq!((state.pill_radius, state.chip_gap, state.line_height), (10.0, 8.0, 18.0));
    }

    #[test]
    fn set_number_still_rejects_geometry_outside_the_controls() {
        // The control surface stays narrow: real tokens that no slider owns
        // are rejected, so a buggy UI cannot rewrite arbitrary geometry.
        for key in ["chip_width", "chip_radius", "island_height", "ws_padding"] {
            let err = set_number(USER_CONFIG, "tokens", key, 9.0).expect_err("rejected");
            assert_eq!(
                err,
                SettingsError::UnknownKey {
                    table: "tokens".into(),
                    key: key.into(),
                    valid: "font_size, pill_radius, chip_gap, line_height".into(),
                },
                "`{key}` must stay outside the v1+T2 surface",
            );
        }
    }

    #[test]
    fn apply_theme_preserves_geometry_and_typography() {
        // A preset swaps palette colors ONLY: shape, spacing and typography
        // survive the swap verbatim (T1 contract extended to the T2 tokens).
        let styled = r##"# styled config
[tokens]
bg = "#1a1b26"
fg = "#c0caf5"
accent = "#7aa2f7"
hover = "#2f334d"
font = "Noto Sans"
font_size = 13
line_height = 20
pill_radius = 9
chip_gap = 7
"##;
        let theme =
            [("bg", "#101010"), ("fg", "#202020"), ("accent", "#303030"), ("hover", "#404040")];
        let out = apply_theme(styled, &theme).expect("theme applies");
        assert_only_lines_changed(styled, &out, &["bg", "fg", "accent", "hover"]);
        let document = parse(&out);
        for (key, value) in
            [("font_size", 13.0), ("line_height", 20.0), ("pill_radius", 9.0), ("chip_gap", 7.0)]
        {
            assert_eq!(
                document.tokens[key],
                Expr::Lit(Lit::Num(value)),
                "preset must keep [{key}]",
            );
        }
    }

    #[test]
    fn apply_theme_replaces_only_the_theme_colors() {
        let theme =
            [("bg", "#101010"), ("fg", "#202020"), ("accent", "#303030"), ("hover", "#404040")];
        let out = apply_theme(USER_CONFIG, &theme).expect("theme applies");
        assert_only_lines_changed(USER_CONFIG, &out, &["bg", "fg", "accent", "hover"]);
        let document = parse(&out);
        assert_eq!(
            document.tokens["bg"],
            Expr::Lit(Lit::Color(Color::rgb(0x10, 0x10, 0x10)))
        );
        assert_eq!(
            document.tokens["fg"],
            Expr::Lit(Lit::Color(Color::rgb(0x20, 0x20, 0x20)))
        );
        assert_eq!(
            document.tokens["accent"],
            Expr::Lit(Lit::Color(Color::rgb(0x30, 0x30, 0x30)))
        );
        assert_eq!(
            document.tokens["hover"],
            Expr::Lit(Lit::Color(Color::rgb(0x40, 0x40, 0x40)))
        );
        // Every other token, comment and table is untouched.
        assert_eq!(document.tokens["font"], Expr::Lit(Lit::Str("Noto Sans".into())));
        assert_eq!(document.tokens["font_size"], Expr::Lit(Lit::Num(12.0)));
        assert_eq!(document.tokens["pill_radius"], Expr::Lit(Lit::Num(15.0)));
        assert_eq!(document.bar.height, 40);
        assert!(out.contains("# background"));
    }

    #[test]
    fn missing_tables_are_created() {
        let bare = "[bar]\nheight = 40\n";

        let out = set_bool(bare, "notifications", "enabled", true).expect("creates the table");
        assert!(out.contains("[notifications]"));
        assert!(parse(&out).notifications.enabled);

        let out = set_bool(bare, "module.tray", "menu", false).expect("creates nested table");
        assert!(out.contains("[module.tray]"));
        assert!(!out.contains("\n[module]\n"), "intermediate table must stay implicit:\n{out}");
        // The bare config has no tray `type`, so Document::parse would reject
        // it; check the raw structure with toml_edit instead.
        let edited: toml_edit::DocumentMut = out.parse().expect("still valid TOML");
        assert_eq!(edited["module"]["tray"]["menu"].as_bool(), Some(false));
    }

    #[test]
    fn apply_theme_writes_the_contrast_trio_and_keeps_custom_tokens() {
        // Caelestia Ink: all seven theme tokens (four core colors plus the
        // contrast trio), on a config that already declares the trio
        // the trio (every changed line edits in place, comments survive).
        let with_trio = r##"# ink config
[tokens]
bg = "#fcf5f3" # surface
fg = "#251b1a"
accent = "#8a4136"
hover = "#f1dcd8"
card = "#f8e7e4"
muted = "#76625f"
on_accent = "#fff8f6"
font = "Noto Sans"
pill_radius = 15
"##;
        let ink = [
            ("bg", "#101010"),
            ("fg", "#202020"),
            ("accent", "#303030"),
            ("hover", "#404040"),
            ("card", "#505050"),
            ("muted", "#606060"),
            ("on_accent", "#707070"),
        ];
        let out = apply_theme(with_trio, &ink).expect("theme applies");
        assert_only_lines_changed(
            with_trio,
            &out,
            &["bg", "fg", "accent", "hover", "card", "muted", "on_accent"],
        );
        let document = parse(&out);
        assert_eq!(document.tokens["card"], Expr::Lit(Lit::Color(Color::rgb(0x50, 0x50, 0x50))));
        assert_eq!(document.tokens["muted"], Expr::Lit(Lit::Color(Color::rgb(0x60, 0x60, 0x60))));
        assert_eq!(
            document.tokens["on_accent"],
            Expr::Lit(Lit::Color(Color::rgb(0x70, 0x70, 0x70)))
        );
        // Custom tokens survive: the theme swaps palette colors only.
        assert_eq!(document.tokens["font"], Expr::Lit(Lit::Str("Noto Sans".into())));
        assert_eq!(document.tokens["pill_radius"], Expr::Lit(Lit::Num(15.0)));
        assert!(out.contains("# ink config"));

        // A config without the trio gains the derived lines, once, in [tokens].
        let bare = "[tokens]\nfont_size = 12\n";
        let out = apply_theme(bare, &ink).expect("theme applies");
        let document = parse(&out);
        assert_eq!(document.tokens["font_size"], Expr::Lit(Lit::Num(12.0)));
        for (key, value) in ink {
            assert_eq!(
                document.tokens[key],
                Expr::Lit(Lit::Color(Color::parse_hex(value).expect("test hex"))),
                "[{key}]"
            );
        }
        assert_eq!(apply_theme(&out, &ink).expect("idempotent"), out);
    }

    #[test]
    fn unknown_table_or_key_is_rejected() {
        assert!(matches!(
            set_bool(USER_CONFIG, "themes", "enabled", true),
            Err(SettingsError::UnknownTable { .. })
        ));
        assert!(matches!(
            set_bool(USER_CONFIG, "notifications", "urgency", true),
            Err(SettingsError::UnknownKey { .. })
        ));
        assert!(matches!(
            set_number(USER_CONFIG, "tokens", "bg", 1.0),
            Err(SettingsError::UnknownKey { .. })
        ));
        assert!(matches!(
            apply_theme(USER_CONFIG, &[("font", "#ffffff")]),
            Err(SettingsError::UnknownColorToken { .. })
        ));
        assert!(matches!(
            apply_theme(USER_CONFIG, &[("bg", "not-a-color")]),
            Err(SettingsError::InvalidColor { .. })
        ));
        assert!(matches!(
            set_number(USER_CONFIG, "bar", "height", f64::NAN),
            Err(SettingsError::InvalidNumber(_))
        ));
    }

    #[test]
    fn invalid_toml_is_rejected() {
        let broken = "[notifications\nenabled = true\n";
        assert!(matches!(
            set_bool(broken, "notifications", "enabled", true),
            Err(SettingsError::InvalidToml(_))
        ));
        assert!(matches!(
            set_number(broken, "bar", "height", 1.0),
            Err(SettingsError::InvalidToml(_))
        ));
        assert!(matches!(
            apply_theme(broken, &[("bg", "#000000")]),
            Err(SettingsError::InvalidToml(_))
        ));
    }

    #[test]
    fn ops_are_idempotent() {
        let once = set_bool(USER_CONFIG, "notifications", "enabled", true).expect("edit applies");
        assert_eq!(
            set_bool(&once, "notifications", "enabled", true).expect("edit applies"),
            once
        );

        let once = set_number(USER_CONFIG, "bar", "height", 44.0).expect("edit applies");
        assert_eq!(set_number(&once, "bar", "height", 44.0).expect("edit applies"), once);

        let theme = [("bg", "#101010"), ("fg", "#202020"), ("accent", "#303030"), ("hover", "#404040")];
        let once = apply_theme(USER_CONFIG, &theme).expect("theme applies");
        assert_eq!(apply_theme(&once, &theme).expect("theme applies"), once);

        // Creating a missing table is idempotent too.
        let bare = "[bar]\nheight = 40\n";
        let once = set_bool(bare, "notifications", "enabled", true).expect("creates the table");
        assert_eq!(
            set_bool(&once, "notifications", "enabled", true).expect("edit applies"),
            once
        );
    }

    #[test]
    fn the_wallpaper_theme_writes_the_core_and_the_declared_extras() {
        // An Ink-shaped document: the extras the preset declares must all
        // refresh (no stale Ink color beside a new wallpaper theme), and
        // one undeclared token must NOT get injected.
        let inked = r##"# user config
[tokens]
bg = "#fcf5f3"          # SURFACE
fg = "#251b1a"          # INK
accent = "#8a4136"      # ACCENT
hover = "#f1dcd8"       # HOVER
card = "#f8e7e4"        # CARD
muted = "#76625f"       # MUTED
on_accent = "#fff8f6"   # ON_ACCENT
urgent = "#5c3431"      # urgent dot
pill = "#f6e1dc"        # PILL
faint = "#b4a4a0"       # FAINT
accent_deep = "#5c3431" # ACCENT_DEEP
umber = "#6e5153"       # UMBER
track = "#f7d9d3"       # TRACK
olive = "#7d7341"       # OLIVE
font = "Rubik"
font_size = 12
"##;
        let palette: Vec<(String, String)> = [
            ("bg", "#fff8f6"),
            ("fg", "#231a16"),
            ("accent", "#8e4d31"),
            ("hover", "#f6e4de"),
            ("card", "#fceae4"),
            ("muted", "#53433e"),
            ("on_accent", "#ffffff"),
            ("urgent", "#93000a"),
            ("pill", "#fef0eb"),
            ("selected", "#ffdbce"), // undeclared: must NOT appear
            ("divider", "#d8c2ba"),
            ("faint", "#d8c2ba"),
            ("accent_deep", "#33120a"),
            ("blush", "#ffdbce"),
            ("track", "#ffdbce"),
            ("umber", "#85736d"),
            ("olive", "#685f30"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let out = apply_wallpaper_theme(inked, &palette).expect("the wallpaper theme applies");
        // Only palette lines changed: comments, font, font_size survive.
        assert_only_lines_changed(
            inked,
            &out,
            &[
                "bg", "fg", "accent", "hover", "card", "muted", "on_accent",
                "urgent", "pill", "faint", "accent_deep", "umber", "track", "olive",
            ],
        );
        let document = parse(&out);
        let color = |key: &str| match &document.tokens[key] {
            Expr::Lit(Lit::Str(text)) => text.clone(),
            // Hex colors parse into the color literal.
            Expr::Lit(Lit::Color(color)) => color.to_hex(),
            other => panic!("{key} not a color: {other:?}"),
        };
        for (key, hex) in [
            ("bg", "#fff8f6"),
            ("fg", "#231a16"),
            ("accent", "#8e4d31"),
            ("hover", "#f6e4de"),
            ("card", "#fceae4"),
            ("muted", "#53433e"),
            ("on_accent", "#ffffff"),
            ("urgent", "#93000a"),
            ("pill", "#fef0eb"),
            ("faint", "#d8c2ba"),
            ("accent_deep", "#33120a"),
            ("umber", "#85736d"),
            ("track", "#ffdbce"),
            ("olive", "#685f30"),
        ] {
            assert_eq!(color(key), hex, "[{key}] refreshed");
        }
        assert!(!document.tokens.contains_key("selected"), "no keys injected");
        assert_eq!(color("font") == "Rubik", true);
    }

    #[test]
    fn a_minimal_config_gets_only_the_seven_core_colors() {
        let bare = "[tokens]\nbg = \"#1a1b26\"\nfont_size = 12\n";
        let palette: Vec<(String, String)> = [
            ("bg", "#fff8f6"),
            ("fg", "#231a16"),
            ("accent", "#8e4d31"),
            ("hover", "#f6e4de"),
            ("card", "#fceae4"),
            ("muted", "#53433e"),
            ("on_accent", "#ffffff"),
            ("pill", "#fef0eb"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let out = apply_wallpaper_theme(bare, &palette).expect("applies");
        let document = parse(&out);
        assert_eq!(
            document.tokens.len(),
            8,
            "the seven core colors + the pre-existing font_size, nothing else"
        );
        assert!(document.tokens.contains_key("font_size"));
        assert!(document.tokens.contains_key("accent"), "the core seven always land");
        assert!(!document.tokens.contains_key("pill"), "an undeclared extra is never injected");
    }

    #[test]
    fn the_wallpaper_theme_is_idempotent_and_rejects_bad_colors() {
        let inked = "[tokens]\nbg = \"#fcf5f3\"\npill = \"#f6e1dc\"\n";
        let palette: Vec<(String, String)> = vec![
            ("bg".to_string(), "#fff8f6".to_string()),
            ("pill".to_string(), "#fef0eb".to_string()),
        ];
        let once = apply_wallpaper_theme(inked, &palette).expect("applies");
        assert_eq!(apply_wallpaper_theme(&once, &palette).expect("applies"), once);
        let bad: Vec<(String, String)> =
            vec![("bg".to_string(), "nope".to_string())];
        assert!(matches!(
            apply_wallpaper_theme(inked, &bad),
            Err(SettingsError::InvalidColor { .. })
        ));
    }

    #[test]
    fn edited_text_round_trips_through_the_read_view() {
        let mut text = USER_CONFIG.to_string();
        text = set_bool(&text, "notifications", "enabled", true).expect("edit applies");
        text = set_bool(&text, "module.tray", "menu", false).expect("edit applies");
        text = set_number(&text, "bar", "height", 48.0).expect("edit applies");
        text = set_number(&text, "bar", "gap", 6.0).expect("edit applies");
        text = set_number(&text, "module.tray", "icon_size", 22.0).expect("edit applies");
        text = set_number(&text, "tokens", "font_size", 13.0).expect("edit applies");
        text = set_number(&text, "tokens", "pill_radius", 9.0).expect("edit applies");
        text = set_number(&text, "tokens", "chip_gap", 7.0).expect("edit applies");
        text = set_number(&text, "tokens", "line_height", 19.0).expect("edit applies");
        text = apply_theme(
            &text,
            &[("bg", "#000000"), ("fg", "#ffffff"), ("accent", "#ff0000"), ("hover", "#00ff00")],
        )
        .expect("theme applies");

        assert_eq!(
            settings_from_document(&parse(&text)),
            SettingsState {
                notifications_enabled: true,
                tray_menu: false,
                workspace_click_switch: true,
                show_title: false,
                bar_height: 48.0,
                tray_icon_size: 22.0,
                font_size: 13.0,
                pill_radius: 9.0,
                chip_gap: 7.0,
                line_height: 19.0,
                bar_gap: 6.0,
                desktop_enabled: false,
                bongo_cat: true,
            }
        );
    }

    // -- The atomic config writer (F16 T5) --------------------------------

    /// A private scratch dir per test (system temp, removed by the test).
    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oh-settings-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn the_atomic_writer_preserves_permissions_and_a_symlink_target() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("atomic");
        let real = dir.join("real.toml");
        std::fs::write(&real, "[tokens]\nbg = \"#000000\"\n").expect("seed");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        write_atomic(&link, b"[tokens]\nbg = \"#ffffff\"\n").expect("atomic write");

        assert_eq!(
            std::fs::read_to_string(&real).expect("target read"),
            "[tokens]\nbg = \"#ffffff\"\n",
            "bytes land in the symlink's target"
        );
        assert!(
            std::fs::symlink_metadata(&link).expect("link").file_type().is_symlink(),
            "the symlink itself survives"
        );
        let mode = std::fs::metadata(&real).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "the target's permissions survive the replacement");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("list")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "no temp file survives a successful rename");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_invalid_candidate_never_replaces_the_file() {
        let dir = scratch("validate");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[tokens]\nbg = \"#000000\"\n").expect("seed");
        let result = write_config_file(
            &path,
            |text| Ok(format!("{text}# edited\n")),
            |_candidate| Err("candidate does not evaluate".to_string()),
            || true,
        );
        assert_eq!(
            result.expect_err("validation rejects"),
            WriteError::Rejected("candidate does not evaluate".to_string())
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("unchanged"),
            "[tokens]\nbg = \"#000000\"\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_external_edit_made_meanwhile_is_detected_not_overwritten() {
        let dir = scratch("concurrent");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[tokens]\nbg = \"#000000\"\n").expect("seed");
        let result = write_config_file(
            &path,
            |text| {
                // An editor saves between our read and our rename.
                std::fs::write(&path, "[tokens]\nbg = \"#123456\"\n").expect("external edit");
                Ok(format!("{text}# edited\n"))
            },
            |_candidate| Ok(()),
            || true,
        );
        assert_eq!(result.expect_err("detected"), WriteError::ConcurrentEdit);
        assert_eq!(
            std::fs::read_to_string(&path).expect("external edit kept"),
            "[tokens]\nbg = \"#123456\"\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_process_writers_are_serialized_under_one_lock() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = scratch("serialized");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[tokens]\nbg = \"#000000\"\n").expect("seed");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let first_path = path.clone();
        let first = std::thread::spawn(move || {
            write_config_file(
                &first_path,
                |text| {
                    entered_tx.send(()).expect("signal");
                    release_rx.recv().expect("release");
                    Ok(format!("{text}# first\n"))
                },
                |_candidate| Ok(()),
                || true,
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first writer entered its critical section");
        let (second_entered_tx, second_entered_rx) = mpsc::channel();
        let second_path = path.clone();
        let second = std::thread::spawn(move || {
            write_config_file(
                &second_path,
                |text| {
                    second_entered_tx.send(()).expect("signal");
                    Ok(format!("{text}# second\n"))
                },
                |_candidate| Ok(()),
                || true,
            )
        });
        assert!(
            second_entered_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "a second in-process writer must wait for the first"
        );
        release_tx.send(()).expect("release the first");
        first.join().expect("first thread").expect("first write");
        second_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the second writer enters after the release");
        second.join().expect("second thread").expect("second write");
        let text = std::fs::read_to_string(&path).expect("final config");
        assert!(
            text.contains("# first") && text.contains("# second"),
            "both edits survive: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_superseded_edit_never_touches_the_file() {
        let dir = scratch("superseded");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[tokens]\nbg = \"#000000\"\n").expect("seed");
        let result = write_config_file(
            &path,
            |text| Ok(format!("{text}# stale\n")),
            |_candidate| Ok(()),
            || false,
        );
        assert_eq!(result.expect_err("superseded"), WriteError::Superseded);
        assert_eq!(
            std::fs::read_to_string(&path).expect("unchanged"),
            "[tokens]\nbg = \"#000000\"\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_no_op_edit_still_runs_the_validator() {
        // The validator is also the producer of the evaluated config the
        // shell applies, so a successful write must run it even when the
        // edited text equals the file (nothing is renamed, but the result is
        // still handed over).
        let dir = scratch("noop-validate");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[tokens]\nbg = \"#000000\"\n").expect("seed");
        let mut validated = false;
        let wrote = write_config_file(
            &path,
            |text| Ok(text.to_string()),
            |_candidate| {
                validated = true;
                Ok(())
            },
            || true,
        )
        .expect("the no-op write succeeds");
        assert!(!wrote, "nothing was renamed");
        assert!(validated, "the producer ran for the unchanged candidate");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_config_is_materialized_from_the_embedded_default() {
        let dir = scratch("materialize");
        let path = dir.join("nested/config.toml");
        let wrote = write_config_file(
            &path,
            |text| Ok(text.replace("font_size = 12", "font_size = 13")),
            |candidate| crate::theme::evaluate_bar_config(candidate).map(|_| ()),
            || true,
        )
        .expect("materialized");
        assert!(wrote);
        let written = std::fs::read_to_string(&path).expect("file exists");
        assert!(written.contains("font_size = 13"));
        assert!(written.contains("[tokens]"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- The "Estilo" writer (F17 T2 S3) -----------------------------------

    /// A commented config WITHOUT a `[desktop]` table: the exact shape the
    /// writer must enrich without touching anything else.
    const BAR_CONFIG_NO_DESKTOP: &str = r##"# my shell config
# keep this header

[tokens]
bg = "#1a1b26" # background
fg = "#c0caf5"
accent = "#7aa2f7"
font = "Noto Sans" # font family
font_size = 12

[module.tray]
type = "tray"
icon_size = 18 # tray icon px

[bar]
height = 40 # bar height
"##;

    #[test]
    fn set_desktop_enabled_on_splices_the_preset_layout_and_needed_modules() {
        let out = set_desktop_enabled(BAR_CONFIG_NO_DESKTOP, true).expect("edit applies");

        // The user's own lines all survive, in order — the edit only adds
        // the preset's sections (the declared modules may interleave next
        // to the existing [module.*] table, the [desktop] block lands at
        // the end).
        let original: Vec<&str> = BAR_CONFIG_NO_DESKTOP.lines().collect();
        let mut rest = out.as_str();
        for line in &original {
            let found = rest.find(line).unwrap_or_else(|| {
                panic!("the user's line {line:?} did not survive:\n{out}")
            });
            rest = &rest[found + line.len()..];
        }

        // The REAL Caelestia layout landed: the shipped preset's [desktop]
        // with its rail groups (not a bare enabled=true).
        let doc = parse(&out);
        assert!(doc.desktop.enabled);
        assert_eq!(doc.desktop.rail.width, 60);
        let names: Vec<_> = doc.desktop.rail.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["workspaces", "window", "system"]);
        assert_eq!(doc.desktop.frame.border, 6);
        assert_eq!(doc.desktop.motion.open_ms, 420);
        assert_eq!(doc.desktop.fonts.sans, "Rubik");

        // The modules the groups reference are declared (the config only
        // had tray), so the whole candidate evaluates.
        for id in ["workspaces", "focused_app", "clock"] {
            assert!(doc.modules.contains_key(id), "missing module {id}");
        }
        crate::theme::evaluate_bar_config(&out).expect("the candidate evaluates");

        // Comments untouched, colors untouched.
        assert!(out.contains("# keep this header"));
        assert!(out.contains("# background"));
        assert!(out.contains("# tray icon px"));
        assert_eq!(doc.tokens["font"], Expr::Lit(Lit::Str("Noto Sans".into())));
        assert_eq!(doc.tokens["bg"], Expr::Lit(Lit::Color(Color::rgb(0x1a, 0x1b, 0x26))));
    }

    #[test]
    fn set_desktop_enabled_flips_only_enabled_when_a_table_exists() {
        let src = "# mine\n[desktop]\nenabled = false # the bar for now\nhot_edges = true\n\n[desktop.rail]\nwidth = 60\n\n[desktop.rail.group]\nname = \"workspaces\"\nmodules = [\"workspaces\"]\n";
        let out = set_desktop_enabled(src, true).expect("edit applies");
        assert!(out.contains("enabled = true # the bar for now"), "decor kept:\n{out}");
        assert!(out.contains("width = 60"), "the existing layout stays");
        assert_only_lines_changed(src, &out, &["enabled"]);

        let off = set_desktop_enabled(&out, false).expect("edit applies");
        assert!(off.contains("enabled = false # the bar for now"));
        assert_only_lines_changed(&out, &off, &["enabled"]);
    }

    #[test]
    fn the_style_round_trips_bar_desktop_bar_on_a_commented_config() {
        // bar -> desktop
        let once = set_desktop_enabled(BAR_CONFIG_NO_DESKTOP, true).expect("on");
        // desktop -> bar: the [desktop] table stays, only the flag flips.
        let back = set_desktop_enabled(&once, false).expect("off");
        assert!(back.contains("[desktop]"));
        assert!(!parse(&back).desktop.enabled);
        assert!(back.contains("# keep this header"));
        assert!(back.contains("width = 60"), "the layout table is kept, not stripped");
        // bar -> desktop again: byte-identical to the first switch.
        let again = set_desktop_enabled(&back, true).expect("on");
        assert_eq!(again, once);
        // An off write with no table is a no-op: the desktop is already off.
        assert_eq!(
            set_desktop_enabled(BAR_CONFIG_NO_DESKTOP, false).expect("off"),
            BAR_CONFIG_NO_DESKTOP
        );
    }

    #[test]
    fn an_inline_desktop_table_keeps_its_decor_and_order() {
        // Verifier S3 #6: an inline `[desktop]` table rewritten through
        // InlineTable::insert dropped the old key and re-appended it,
        // reordering the table and losing its decor. Flip the value in
        // place instead: the line keeps its shape and comment.
        // Non-default inner decor (extra padding, no gap before the
        // second key): an insert-replace would reformat it wholesale.
        let src = "desktop = {  enabled = false,hot_edges = true } # framed\n[bar]\nheight = 40\n";
        let out = set_desktop_enabled(src, true).expect("edit applies");
        assert!(
            out.contains("desktop = {  enabled = true,hot_edges = true } # framed"),
            "only the flag flips, position and comment stay:\n{out}"
        );
        assert!(parse(&out).desktop.enabled);
        let off = set_desktop_enabled(&out, false).expect("edit applies");
        assert!(
            off.contains("desktop = {  enabled = false,hot_edges = true } # framed"),
            "the round trip is stable:\n{off}"
        );
    }

    #[test]
    fn an_inline_module_map_gains_the_missing_rail_modules() {
        // Verifier S3 #7: a valid inline `module = { ... }` map was
        // rejected whole (NotATable) when the writer needed to declare a
        // missing rail module. Inline maps stay inline: the new module
        // joins the map, the user's entries keep their bytes.
        let src = "module = { tray = { type = \"tray\" } }\n[tokens]\nbg = \"#1a1b26\"\n";
        let out = set_desktop_enabled(src, true).expect("edit applies");
        let doc = parse(&out);
        assert!(doc.desktop.enabled);
        for id in ["workspaces", "focused_app", "clock"] {
            assert!(doc.modules.contains_key(id), "missing module {id} declared:\n{out}");
        }
        assert!(doc.modules.contains_key("tray"), "the user's own entry stays");
        crate::theme::evaluate_bar_config(&out).expect("the candidate evaluates");
        assert!(out.contains("type = \"tray\""), "the user's inline tray entry survives");

        // A genuine non-table stays an error.
        let bad = "module = 3\n[bar]\nheight = 40\n";
        assert!(matches!(
            set_desktop_enabled(bad, true),
            Err(SettingsError::NotATable { .. })
        ));
    }

    #[test]
    fn set_desktop_enabled_rejects_a_non_table_desktop() {
        let src = "desktop = 3\n[bar]\nheight = 40\n";
        assert!(matches!(
            set_desktop_enabled(src, true),
            Err(SettingsError::NotATable { .. })
        ));
    }

    #[test]
    fn an_implicit_desktop_table_gains_its_header_and_flips() {
        // `[desktop.rail]` without a `[desktop]` header: the existing
        // table is kept and the new key must not render under the
        // previous section.
        let src = "# mine\n[module.workspaces]\ntype = \"workspaces\"\n\n[desktop.rail]\nwidth = 60\n\n[[desktop.rail.group]]\nname = \"workspaces\"\nmodules = [\"workspaces\"]\n";
        let out = set_desktop_enabled(src, true).expect("edit applies");
        let doc = parse(&out);
        assert!(doc.desktop.enabled);
        assert_eq!(doc.desktop.rail.width, 60);
        assert_eq!(doc.desktop.rail.groups.len(), 1);
        assert!(out.contains("# mine"), "comments survive:\n{out}");
        assert_eq!(out.matches("width = 60").count(), 1, "the rail line is kept once");
        // The rendered header order keeps [desktop] ahead of [desktop.rail].
        let desktop_header = out.find("[desktop]").expect("explicit header");
        let rail_header = out.find("[desktop.rail]").expect("rail header");
        assert!(desktop_header < rail_header, "[desktop] renders before [desktop.rail]:\n{out}");
        // Off flips in place, header stays explicit.
        let off = set_desktop_enabled(&out, false).expect("edit applies");
        assert!(!parse(&off).desktop.enabled);
    }

    #[test]
    fn set_desktop_enabled_is_idempotent() {
        let once = set_desktop_enabled(BAR_CONFIG_NO_DESKTOP, true).expect("on");
        assert_eq!(set_desktop_enabled(&once, true).expect("on"), once);
    }

    #[test]
    fn set_desktop_enabled_declares_only_the_missing_rail_modules() {
        let with_modules = format!(
            "{BAR_CONFIG_NO_DESKTOP}\n[module.workspaces]\ntype = \"workspaces\"\n\n[module.clock]\ntype = \"clock\"\n"
        );
        let out = set_desktop_enabled(&with_modules, true).expect("on");
        // Pre-declared modules are never duplicated; the missing ones land
        // exactly once.
        for id in ["workspaces", "clock", "tray"] {
            assert_eq!(
                out.matches(&format!("[module.{id}]")).count(),
                1,
                "module {id} must be declared exactly once:\n{out}"
            );
        }
        assert_eq!(out.matches("[module.focused_app]").count(), 1);
        assert_eq!(out.matches("[desktop]\n").count(), 1, "one [desktop] header:\n{out}");
    }

    #[test]
    fn a_config_without_a_trailing_newline_still_gets_a_clean_section() {
        let src = "[bar]\nheight = 40";
        let out = set_desktop_enabled(src, true).expect("on");
        assert!(
            out.starts_with("[bar]\nheight = 40\n"),
            "a glued header breaks TOML:\n{out}"
        );
        crate::theme::evaluate_bar_config(&out).expect("evaluates");
    }

    #[test]
    fn read_view_carries_desktop_enabled() {
        let doc = parse(BAR_CONFIG_NO_DESKTOP);
        assert!(!settings_from_document(&doc).desktop_enabled);
        let doc = parse(&set_desktop_enabled(BAR_CONFIG_NO_DESKTOP, true).expect("on"));
        assert!(settings_from_document(&doc).desktop_enabled);
    }

    #[test]
    fn the_panel_writer_turns_the_desktop_on_a_materialized_default() {
        // The no-config-file case behaves exactly like the panel always
        // has: the edit starts from the embedded default and the file
        // materializes atomically on the first write.
        let dir = scratch("desktop-default");
        let path = dir.join("config.toml");
        let wrote = write_config_file(
            &path,
            |text| set_desktop_enabled(text, true).map_err(|err| err.to_string()),
            |candidate| crate::theme::evaluate_bar_config(candidate).map(|_| ()),
            || true,
        )
        .expect("materialized");
        assert!(wrote);
        let written = std::fs::read_to_string(&path).expect("file exists");
        let doc = parse(&written);
        assert!(doc.desktop.enabled);
        assert_eq!(doc.desktop.rail.groups.len(), 3, "the preset's rail groups landed");
        crate::theme::evaluate_bar_config(&written).expect("evaluates");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wallpaper_theme_never_retypes_an_extra_token_that_is_not_a_color() {
        // `pill` is a number consumed by `odd = "pill * 2"`: replacing
        // it with a hex color would break the document's evaluation.
        let text = "[tokens]\npill = 3\nodd = \"pill * 2\"\nbg = \"#000000\"\n";
        let palette = vec![
            ("pill".to_string(), "#ff0000".to_string()),
            ("odd".to_string(), "#00ff00".to_string()),
            ("bg".to_string(), "#ffffff".to_string()),
        ];
        let out = apply_wallpaper_theme(text, &palette).expect("applies");
        let document = parse(&out);
        assert_eq!(
            document.tokens["pill"],
            Expr::Lit(Lit::Num(3.0)),
            "a numeric token is never retyped"
        );
        assert_eq!(
            document.tokens["odd"],
            Expr::Lit(Lit::Str("pill * 2".into())),
            "a derived expression is never retyped"
        );
        assert_eq!(
            document.tokens["bg"],
            Expr::Lit(Lit::Color(Color::rgb(0xff, 0xff, 0xff))),
            "the core color still lands"
        );
    }
}
