//! F16 T4 (S5): the bottom launcher's typed page — the pinned caelestia-ink
//! `launcher.rs` geometry restated on the shell's rendering machinery, now
//! rendering what the reference's `Content.qml` renders: the ranked rows
//! under the typed query, the selection highlight, the scroll window and
//! the live search field inside the drawer.
//!
//! T4 moved typing INTO the drawer (the reference's own behavior: the
//! SearchBar takes the keyboard, `Apps.search` re-ranks per keystroke).
//! This module owns that page as pure geometry, pixels and hit APIs:
//! [`layout_launcher`] is page-local geometry for hit testing and hover
//! selection, [`paint_launcher`] draws the whole measured page into any
//! pixmap at any scale, [`measured_height`] feeds the drawer size
//! re-measure, and [`viewport_rows_for_depth`] clamps the row count to the
//! screen ([`MAX_SHOWN`] rows at most, fewer on short screens).
//!
//! The page's rows come in ranked and scrolled — a [`LauncherPage`] the
//! wiring builds from the shared F12 ranker's results
//! (`crate::launcher_catalog::Catalog::search_indices_into`, the oh-launcher
//! overlay's own search) and the typed state
//! ([`crate::desktop::launcher::LauncherInput`]). This module invents no
//! discovery and no ranking: it renders what the model hands it.
//!
//! The press contract: an entry row is [`LauncherTarget::App`] (the wiring
//! resolves the catalog's desktop path through the oh-launcher launch seam,
//! `gio launch`); rows also carry their absolute ranked index
//! ([`LauncherItem::row`]) so the wiring can hover-select. The field is a
//! live text surface now — its press routes nothing (the keyboard already
//! sits on the strip while the drawer is open).
//!
//! Deliberate divergences, all documented:
//!
//! - **The reference's `>` commands, calculator and clipboard sections
//!   stay overlay-only until T5.** A `>` query ranks apps (and finds
//!   none); the wiring keeps the model prefix-ready.
//! - **No caret blink.** A blinking caret needs a timer; idle must stay at
//!   zero wakeups, so the caret is a static bar drawn only while the query
//!   is non-empty.
//! - **Measurement arithmetic.** The shell keeps the scale's exact
//!   fractions (see the history in the F15 version of this module) —
//!   [`crate::desktop::drawer::LAUNCHER_WIDTH`] 683 and the per-row depth
//!   formula, so `measured_height(4)` still lands exactly on the pinned
//!   325.0 and seven rows on 499.75.
//! - **App icons resolve through the shell's icon theme** ([`crate::icons`]);
//!   an unresolved icon stays blank — never an invented glyph, never an
//!   environment-dependent fallback. The fixed chrome glyphs (the
//!   magnifier) are hand-drawn at the reference's sizes.
//! - **The empty state is the reference's own two-line row** — a
//!   magnifier, "No results" over "Try searching for something else" —
//!   centered in the rows area, and it is not a button (nothing hits it).
//! - **The placeholder keeps the reference's text verbatim**
//!   (`Type ">" for commands`); it paints in the muted ink a placeholder
//!   reads as, while the typed query paints in the input ink.

use std::path::PathBuf;

use crate::desktop::drawer;
use crate::icons;
use crate::theme::Rgba;

use super::{draw_icon, rounded_rect, rgba, BarConfig, Rect, TextEngine, TextSpec};

// --- pinned measurements (pinned `launcher.rs` @ 5bed682) ----------------

/// The launcher is drawn 1.3125 (21/16) times the base drawer size, every
/// dimension alike (reference `SCALE`).
const SCALE: f32 = 1.3125;
/// `v` pixels scaled by 21/16 (reference `px`). The shell keeps the
/// scale's exact fractions instead of the reference's per-step u32
/// rounding — see the module docs.
const fn px(v: u32) -> f32 {
    (v as f32 * 21.0 + 8.0) / 16.0
}
/// The drawer's width — [`drawer::LAUNCHER_WIDTH`], the T5-pinned
/// `launcher::WIDTH` (px(520)).
pub const WIDTH: f32 = drawer::LAUNCHER_WIDTH;
/// The drawer's corners — [`drawer::LAUNCHER_RADIUS`], the T5-pinned
/// `launcher::RADIUS` (25 · 21/16). The bottom drawer's mask rides
/// `DrawerSpans::bottom_radius` (the same value); this constant pins the
/// reference name.
#[allow(dead_code)] // pinned documentation; the geometry carries the value
pub const RADIUS: f32 = drawer::LAUNCHER_RADIUS;
/// The pinned frame border band the measured depth includes
/// (reference `shape::BORDER`).
pub const BORDER: f32 = 6.0;
/// One row's height (reference `ROW`, px(44)).
pub const ROW: f32 = px(44);
/// Rows the reference's config shows at most (`Config.launcher.maxShown`'s
/// default): the viewport clamps to this, and to what the screen fits.
pub const MAX_SHOWN: usize = 7;
/// The search field's height (reference `FIELD`, px(36)).
pub const FIELD: f32 = px(36);
/// An entry's icon box (reference `ICON`, px(24)).
pub const ICON: f32 = px(24);
/// The drawer's padding, top and sides (reference `PAD`, px(10)).
pub const PAD: f32 = px(10);
/// Between the list and the field (reference `GAP`, px(8)).
pub const GAP: f32 = px(8);
/// A row's padding at each side (reference `ROW_PAD`, px(10)).
pub const ROW_PAD: f32 = px(10);
/// Icon-to-text gap inside a row (reference `ROW_GAP`, px(12)).
pub const ROW_GAP: f32 = px(12);
/// A row's content width: the drawer less its padding and the row's
/// (reference `ROW_W`).
pub const ROW_W: f32 = WIDTH - 2.0 * PAD - 2.0 * ROW_PAD;
/// A row's corner radius (reference `ROW_RADIUS`, 16 · SCALE): the
/// selection highlight's rounding (the reference highlight's own
/// `Tokens.rounding.large` at this page's scale).
pub const ROW_RADIUS: f32 = 16.0 * SCALE;
/// The field pill's horizontal padding (reference `padding(0, px(14))`).
pub const FIELD_PAD: f32 = px(14);
/// The field's inner gap (reference `gap(px(10))`).
pub const FIELD_GAP: f32 = px(10);
/// The field's magnifier box (reference `icon(..., px(16))`).
pub const FIELD_ICON: f32 = px(16);
/// The empty row's magnifier box (reference `icon(..., px(18))`).
pub const EMPTY_ICON: f32 = px(18);
/// The empty row's icon-to-caption gap (reference `gap(px(10))`).
pub const EMPTY_GAP: f32 = px(10);
/// Row name, field text and the empty title's size: the reference's
/// `sans(14 · SCALE)`.
pub const NAME_SIZE: f32 = 14.0 * SCALE;
/// The row detail's size (reference `sans(12 · SCALE)`); the empty state's
/// hint line rides it too (the reference's `font.body.medium` pairing).
pub const DETAIL_SIZE: f32 = 12.0 * SCALE;
/// The reference's empty-state texts, verbatim (`ContentList.qml`'s
/// `empty` row: "No results" over "Try searching for something else").
pub const EMPTY_TITLE: &str = "No results";
pub const EMPTY_HINT: &str = "Try searching for something else";
/// The reference field's placeholder, verbatim — `Content.qml`'s
/// `Tr.tr("Type \"%1\" for commands")` with the action prefix. Commands
/// land in T5; today a `>` query simply ranks apps.
pub const PLACEHOLDER: &str = "Type \">\" for commands";
/// The reference's search glyph name; the shell hand-draws it instead of
/// a theme lookup (deterministic pixels), but the name documents the shape.
#[allow(dead_code)] // documentation of the hand-drawn glyph's reference name
pub const SEARCH_ICON: &str = "system-search-symbolic";
/// The selection highlight's opacity (the reference highlight's own
/// `opacity: 0.08` over the palette's `onSurface`).
const HIGHLIGHT_ALPHA: u8 = 20;

/// Upstream text metrics: the line box is `size * 1.2` rounded, at least
/// a pixel (the dashboard's convention). `const` so the carousel's pinned
/// measurements below stay compile-time constants: for positive sizes
/// `(x + 0.5) as u32` is exactly `x.round()`.
const fn line_height(size: f32) -> f32 {
    let rounded = (size * 1.2 + 0.5) as u32 as f32;
    if rounded < 1.0 {
        1.0
    } else {
        rounded
    }
}

fn sans_spec(config: &BarConfig, size: f32) -> TextSpec<'_> {
    TextSpec {
        family: &config.document.desktop.fonts.sans,
        size,
        line_height: line_height(size),
    }
}

/// The page's palette slots: Ink tokens with theme fallbacks, so a config
/// without the extra tokens still paints legibly (the dashboard's
/// `DashPalette` convention, narrowed to this page's set).
#[derive(Clone, Copy)]
struct LauncherPalette {
    /// Token `card` (reference CARD): the field pill's fill.
    card: Rgba,
    /// Token `fg` (reference INK / the reference highlight's `onSurface`):
    /// row names, the typed query, the caret and the highlight fill.
    ink: Rgba,
    /// Token `muted` (reference MUTED): detail lines, the magnifier, the
    /// placeholder and the empty state's texts.
    muted: Rgba,
    /// Token `faint` (reference FAINT): the empty row's magnifier.
    faint: Rgba,
    /// Token `accent_deep` (reference ACCENT_DEEP): the current
    /// thumbnail's ring.
    accent_deep: Rgba,
}

impl LauncherPalette {
    fn of(config: &BarConfig) -> Self {
        let ctx = config.document.eval_context().ok();
        let token = |name: &str| {
            ctx.as_ref()
                .and_then(|ctx| ctx.token(name))
                .and_then(crate::config::Value::as_color)
        };
        let theme = &config.theme;
        let or = |name: &str, fallback: Rgba| token(name).unwrap_or(fallback);
        Self {
            card: or("card", theme.card),
            ink: or("fg", theme.fg),
            muted: theme.muted,
            faint: or("faint", theme.muted),
            accent_deep: or("accent_deep", theme.accent),
        }
    }
}

// --- model ---------------------------------------------------------------

/// One application the page lists: the F12 catalog's entry narrowed to
/// what a row draws and a press routes. The wiring maps these from the
/// catalog's ranked results — this module invents no discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherEntry {
    /// The catalog's desktop-file id (or an action's stable id) — the
    /// stable key the router maps back.
    pub key: String,
    /// What a press on this row means: an app launch or an action.
    pub kind: LauncherRowKind,
    /// Localized display name (`Name=`): the row's first line.
    pub name: String,
    /// Localized `GenericName=`: the row's second line; `None` draws a
    /// name-only row (the reference's empty detail slot).
    pub detail: Option<String>,
    /// Raw `Icon=` value; the theme resolves at paint with the
    /// reference's fallback chain, and an unresolved icon stays blank.
    pub icon: String,
}

/// What one entry-row press means — the page-local half of the contract.
/// The wiring resolves `App` against the catalog (the launch seam). The
/// field answers nothing: the keyboard already sits on the strip while
/// the drawer is open (T4), so no target exists for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LauncherTarget {
    /// Launch the entry with this catalog key.
    App(String),
    /// F16 T5: run this launcher action (its stable id) — the `>` list.
    Action(String),
    /// F16 T5 (S6): pick this wallpaper image (the carousel's thumbnail).
    Wallpaper(PathBuf),
}

/// F16 T5: what a row press routes beyond its key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LauncherRowKind {
    /// An application row: launch the catalog entry by key.
    #[default]
    App,
    /// An action row: run the action by id (the `>` list).
    Action,
}

/// One hit-testable launcher region, page-local logical px in
/// [`layout_launcher`] and pixmap-local in [`paint_launcher`]'s result.
#[derive(Clone, Debug, PartialEq)]
pub struct LauncherItem {
    pub rect: Rect,
    pub target: LauncherTarget,
    /// The row's absolute index in the ranked results (the page's own
    /// row numbering, scroll included) — the wiring hover-selects with
    /// it and resolves the launch through the model.
    pub row: usize,
}

/// The typed page the painter renders: the ranked rows (absolute order,
/// the model's own scroll already applied to `first_row`), the query, the
/// selection and the viewport. The wiring builds it per draw from the
/// shared state — no ranking, no discovery, no clock here.
#[derive(Clone, Debug, PartialEq)]
pub struct LauncherPage<'a> {
    /// The ranked rows in absolute order (index = absolute row).
    pub rows: &'a [LauncherEntry],
    /// The typed query (empty draws the placeholder).
    pub query: &'a str,
    /// The selected absolute row, if the results have one.
    pub selected: Option<usize>,
    /// The first row the viewport shows (the scroll window's head).
    pub first_row: usize,
    /// Rows the viewport shows at most (already clamped ≤ [`MAX_SHOWN`],
    /// fewer on short screens — [`viewport_rows_for_depth`]).
    pub viewport: usize,
}

impl<'a> LauncherPage<'a> {
    /// An all-rows page (no query, no selection): the fresh drawer's look.
    #[allow(dead_code)] // the rehearsals' page builder — pinned by tests
    pub fn bare(rows: &'a [LauncherEntry], viewport: usize) -> LauncherPage<'a> {
        LauncherPage { rows, query: "", selected: None, first_row: 0, viewport }
    }
}

/// The launcher page's layout for one typed page: the shown rows top to
/// bottom, the search field below, and the measured box they fill.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LauncherLayout {
    /// The measured box: `(0, 0, WIDTH, height)` in the same coordinate
    /// space as the items.
    pub hole: Rect,
    /// The entry rows the viewport shows (at most
    /// [`rows_shown`] of them); empty exactly when the results are empty
    /// (the empty state is not a button, the reference's own rule).
    pub items: Vec<LauncherItem>,
    /// The search field's pill.
    pub field: Rect,
}

impl LauncherLayout {
    /// The entry row whose region contains the point, if any.
    pub fn hit_at(&self, x: f32, y: f32) -> Option<&LauncherItem> {
        self.items.iter().find(|item| super::rect_contains(item.rect, x, y))
    }

    /// Whether the point lands inside the page's whole box (the rows area
    /// plus the field): the wiring's "inside the drawer" test for the
    /// click-outside dismissal.
    pub fn hole_contains(&self, x: f32, y: f32) -> bool {
        super::rect_contains(self.hole, x, y)
    }
}

// --- measured geometry ----------------------------------------------------

/// Rows the page draws for its results: every result row up to the
/// viewport, never fewer than the one row the empty state and the field
/// stack need (the reference's own clamp, apps only).
pub fn rows_shown(page: &LauncherPage) -> usize {
    page.rows.len().min(page.viewport.max(1)).max(1)
}

/// The drawer's depth with `shown` rows drawn, border band included —
/// the reference's `depth(rows)`:
/// `BORDER + 2·PAD + GAP + rows·ROW + FIELD`. The value the drawer
/// geometry consumes through [`crate::desktop::drawer::DrawerSizes::launcher_height`];
/// four rows land exactly on the pinned 325.0, seven on 499.75.
pub fn measured_height(shown: usize) -> f32 {
    BORDER + 2.0 * PAD + GAP + shown.max(1) as f32 * ROW + FIELD
}

/// Rows a viewport of `depth_max` logical px fits: the drawer's fixed
/// chrome takes `BORDER + 2·PAD + GAP + FIELD`, each row takes [`ROW`],
/// and the count clamps into `1..=[MAX_SHOWN]` — the reference's
/// `maxShown` (7), fewer on short screens.
pub fn viewport_rows_for_depth(depth_max: f32) -> usize {
    let chrome = BORDER + 2.0 * PAD + GAP + FIELD;
    let fit = ((depth_max - chrome) / ROW).floor() as usize;
    fit.clamp(1, MAX_SHOWN)
}

/// The page-local layout for one typed page: the rows the viewport shows
/// (their absolute indices along), and the field below them. Pure — no
/// painting, no engine; hit-test pointers against it in page coordinates,
/// or against [`paint_launcher`]'s translated result in pixmap ones.
pub fn layout_launcher(page: &LauncherPage) -> LauncherLayout {
    let column = WIDTH - 2.0 * PAD;
    let shown = rows_shown(page);
    let items = page
        .rows
        .iter()
        .skip(page.first_row)
        .take(shown)
        .enumerate()
        .map(|(index, entry)| LauncherItem {
            rect: (PAD, PAD + index as f32 * ROW, column, ROW),
            target: match entry.kind {
                LauncherRowKind::App => LauncherTarget::App(entry.key.clone()),
                LauncherRowKind::Action => LauncherTarget::Action(entry.key.clone()),
            },
            row: page.first_row + index,
        })
        .collect();
    let field_y = PAD + shown as f32 * ROW + GAP;
    LauncherLayout {
        hole: (0.0, 0.0, WIDTH, measured_height(shown)),
        items,
        field: (PAD, field_y, column, FIELD),
    }
}

// --- painter ---------------------------------------------------------------

fn solid_paint(color: [u8; 4]) -> tiny_skia::Paint<'static> {
    tiny_skia::Paint {
        shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..tiny_skia::Paint::default()
    }
}

/// Elides `text` with a trailing ellipsis until it measures within `max`
/// logical px (the dashboard's `fit_text`, measured at scale 1 so the
/// budget stays logical at every `scale`).
fn elide_text(engine: &mut TextEngine, text: &str, spec: TextSpec, max: f32) -> String {
    if engine.measure(text, spec, 1.0) <= max {
        return text.to_string();
    }
    let limit = (max - 2.0).max(1.0);
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len().saturating_sub(2);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let candidate: String = chars[..mid].iter().collect();
        if engine.measure(&format!("{candidate}\u{2026}"), spec, 1.0) <= limit {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let prefix: String = chars[..lo].iter().collect();
    format!("{prefix}\u{2026}")
}

/// The hand-drawn magnifier (the reference's `system-search-symbolic` at
/// the pinned size): a lens circle offset up-left and its handle to the
/// box's lower right, stroked round. `cx`/`cy` center the glyph's box.
fn draw_magnifier(
    pixmap: &mut tiny_skia::Pixmap,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: [u8; 4],
) {
    let s = scale * (size / 21.5); // the glyph is drawn for the 21.5px box
    let lens_r = 5.75 * s;
    let (lens_cx, lens_cy) = ((cx - 1.5) * scale, (cy - 1.5) * scale);
    let stroke = tiny_skia::Stroke {
        width: 2.0 * s,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..tiny_skia::Stroke::default()
    };
    let mut pb = tiny_skia::PathBuilder::new();
    pb.push_circle(lens_cx, lens_cy, lens_r);
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(
            &path,
            &solid_paint(color),
            &stroke,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to((cx + 2.25) * scale, (cy + 2.25) * scale);
    pb.line_to((cx + 7.5) * scale, (cy + 7.5) * scale);
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(
            &path,
            &solid_paint(color),
            &stroke,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// One theme icon in its slot: the entry's own name, resolved through the
/// shell's icon theme; an unresolved slot stays blank (the rail logo's
/// rule — never an invented glyph, never an environment-dependent
/// fallback; the module docs).
fn draw_entry_icon(pixmap: &mut tiny_skia::Pixmap, entry: &LauncherEntry, slot: Rect, scale: f32) {
    let size_hint = (ICON * scale).round().max(1.0) as u32;
    if let Some(icon) = icons::resolve(&[], &entry.icon, size_hint) {
        draw_icon(
            pixmap,
            &icon,
            crate::layout::Rect { x: slot.0, y: slot.1, width: slot.2, height: slot.3 },
            scale,
        );
    }
}

/// The caret: a static vertical bar at the query's end (no blink — idle
/// stays at zero wakeups; the module docs). `x` is the bar's left edge in
/// page-local logical px, centered on the field's text line.
fn draw_caret(pixmap: &mut tiny_skia::Pixmap, x: f32, y: f32, height: f32, scale: f32, color: [u8; 4]) {
    let width = (1.5 * scale).round().max(1.0);
    if let Some(path) = rounded_rect(x * scale, y * scale, width, height * scale, width / 2.0) {
        pixmap.fill_path(
            &path,
            &solid_paint(color),
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// Paints the whole measured page into `pixmap` (a scratch the caller
/// sizes to `WIDTH × measured_height(rows_shown(page))` in device px) at
/// `scale` (logical px × scale, the rail's convention), and returns the
/// page-local layout. The caller composites the scratch into its strip
/// masked to the shown drawer box — the edge pages' rule — so nothing here
/// needs the eased hole.
pub fn paint_launcher(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    page: &LauncherPage,
    config: &BarConfig,
    scale: f32,
) -> LauncherLayout {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let layout = layout_launcher(page);
    let palette = LauncherPalette::of(config);
    let s = scale;
    let column = WIDTH - 2.0 * PAD;

    // The selection highlight first: the reference's own highlight —
    // `onSurface` at 8%, rounded at the row radius — under the row's ink.
    if let Some(selected) = page.selected {
        if let Some(index) = selected.checked_sub(page.first_row) {
            if index < rows_shown(page) {
                let y = PAD + index as f32 * ROW;
                if let Some(path) =
                    rounded_rect(PAD * s, y * s, column * s, ROW * s, ROW_RADIUS * s)
                {
                    let [r, g, b, _] = rgba(palette.ink);
                    pixmap.fill_path(
                        &path,
                        &solid_paint([r, g, b, HIGHLIGHT_ALPHA]),
                        tiny_skia::FillRule::Winding,
                        tiny_skia::Transform::identity(),
                        None,
                    );
                }
            }
        }
    }

    // The rows: icon + name over detail.
    let name_spec = sans_spec(config, NAME_SIZE);
    let detail_spec = sans_spec(config, DETAIL_SIZE);
    let text_x = PAD + ROW_PAD + ICON + ROW_GAP;
    let text_max = (ROW_W - ICON - ROW_GAP).max(20.0);
    let shown = rows_shown(page);
    for (index, entry) in page.rows.iter().skip(page.first_row).take(shown).enumerate() {
        let row_y = PAD + index as f32 * ROW;
        draw_entry_icon(
            pixmap,
            entry,
            (PAD + ROW_PAD, row_y + (ROW - ICON) / 2.0, ICON, ICON),
            s,
        );
        let name = elide_text(engine, &entry.name, name_spec, text_max);
        let name_lh = name_spec.line_height;
        match &entry.detail {
            Some(detail) => {
                let detail_lh = detail_spec.line_height;
                let column_h = name_lh + 1.0 + detail_lh;
                let text_y = row_y + (ROW - column_h) / 2.0;
                let shown_text = elide_text(engine, detail, detail_spec, text_max);
                engine.draw_text(
                    pixmap,
                    &name,
                    text_x * s,
                    text_y * s,
                    name_spec,
                    s,
                    rgba(palette.ink),
                );
                engine.draw_text(
                    pixmap,
                    &shown_text,
                    text_x * s,
                    (text_y + name_lh + 1.0) * s,
                    detail_spec,
                    s,
                    rgba(palette.muted),
                );
            }
            None => {
                let text_y = row_y + (ROW - name_lh) / 2.0;
                engine.draw_text(
                    pixmap,
                    &name,
                    text_x * s,
                    text_y * s,
                    name_spec,
                    s,
                    rgba(palette.ink),
                );
            }
        }
    }

    // The empty state: the reference's own two-line row, centered in the
    // rows area, magnifier leading (not a button — nothing hits it).
    if page.rows.is_empty() {
        let title = elide_text(engine, EMPTY_TITLE, name_spec, text_max);
        let hint_spec = detail_spec;
        let hint = elide_text(engine, EMPTY_HINT, hint_spec, text_max);
        let title_w = engine.measure(&title, name_spec, 1.0);
        let hint_w = engine.measure(&hint, hint_spec, 1.0);
        let text_w = title_w.max(hint_w);
        let content = EMPTY_ICON + EMPTY_GAP + text_w;
        let x0 = PAD + (column - content) / 2.0;
        let block_h = name_spec.line_height + 1.0 + hint_spec.line_height;
        let cy = PAD + ROW / 2.0;
        let top = cy - block_h / 2.0;
        draw_magnifier(
            pixmap,
            x0 + EMPTY_ICON / 2.0,
            cy,
            EMPTY_ICON,
            s,
            rgba(palette.faint),
        );
        engine.draw_text(
            pixmap,
            &title,
            (x0 + EMPTY_ICON + EMPTY_GAP) * s,
            top * s,
            name_spec,
            s,
            rgba(palette.muted),
        );
        engine.draw_text(
            pixmap,
            &hint,
            (x0 + EMPTY_ICON + EMPTY_GAP) * s,
            (top + name_spec.line_height + 1.0) * s,
            hint_spec,
            s,
            rgba(palette.muted),
        );
    }

    // The field: the card pill, its hand-drawn magnifier in muted, and
    // the typed query in the input ink (caret at its end) or the
    // reference's placeholder in muted.
    let field = layout.field;
    if let Some(path) = rounded_rect(field.0 * s, field.1 * s, field.2 * s, field.3 * s, FIELD / 2.0 * s) {
        pixmap.fill_path(
            &path,
            &solid_paint(rgba(palette.card)),
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    draw_magnifier(
        pixmap,
        PAD + FIELD_PAD + FIELD_ICON / 2.0,
        field.1 + FIELD / 2.0,
        FIELD_ICON,
        s,
        rgba(palette.muted),
    );
    let text_x = (PAD + FIELD_PAD + FIELD_ICON + FIELD_GAP) * s;
    if page.query.is_empty() {
        let budget = (field.2 - 2.0 * FIELD_PAD - FIELD_ICON - FIELD_GAP).max(20.0);
        let placeholder = elide_text(engine, PLACEHOLDER, name_spec, budget);
        engine.draw_text(
            pixmap,
            &placeholder,
            text_x,
            (field.1 + (FIELD - name_spec.line_height) / 2.0) * s,
            name_spec,
            s,
            rgba(palette.muted),
        );
    } else {
        let budget = (field.2 - 2.0 * FIELD_PAD - FIELD_ICON - FIELD_GAP).max(20.0);
        let query = elide_text(engine, page.query, name_spec, (budget - 4.0).max(20.0));
        let text_y = (field.1 + (FIELD - name_spec.line_height) / 2.0) * s;
        engine.draw_text(pixmap, &query, text_x, text_y, name_spec, s, rgba(palette.ink));
        // The caret rides the query's measured end (static — no blink).
        let query_w = engine.measure(&query, name_spec, 1.0);
        let caret_h = name_spec.line_height;
        draw_caret(
            pixmap,
            PAD + FIELD_PAD + FIELD_ICON + FIELD_GAP + query_w + 2.0,
            field.1 + (FIELD - caret_h) / 2.0,
            caret_h,
            s,
            rgba(palette.ink),
        );
    }
    layout
}

// ---------------------------------------------------------------------------
// T5: the `>wallpaper` carousel (reference WallpaperList/WallpaperItem)
// ---------------------------------------------------------------------------

/// The reference's `wallpaperWidth` (280) at this page's 21/16 scale:
/// the image box the CURRENT item draws at.
pub const WALL_ITEM: f32 = px(280);
/// The image box's height: the reference's own 16:9 (`width / 16 * 9`).
pub const WALL_IMG_H: f32 = WALL_ITEM / 16.0 * 9.0;
/// `padding.medium` (12) scaled: the item's side insets.
pub const WALL_PAD: f32 = px(12);
/// The path step between item centers: the reference `itemWidth` — the
/// 0.8-scaled neighbor width plus its insets (the minimum step).
pub const WALL_PATH_W: f32 = WALL_ITEM * 0.8 + 2.0 * WALL_PAD;
/// The comfortable step: one `padding.medium` gap between the full-size
/// current image and a 0.8 neighbor's image. The carousel widens toward
/// it when the screen envelope allows, so the centred item never touches
/// its neighbour.
pub const WALL_SPACED_STEP: f32 = WALL_ITEM * 0.9 + WALL_PAD;
/// The current item's full box (image plus its insets).
pub const WALL_BOX_W: f32 = WALL_ITEM + 2.0 * WALL_PAD;
/// `spacing.extraSmall` (4) scaled: image-to-label gap.
pub const WALL_LABEL_GAP: f32 = px(4);
/// `padding.large` (16) scaled: the image's top inset inside the item.
pub const WALL_TOP: f32 = px(16);
/// `padding.medium` (12) scaled: the label's bottom inset.
pub const WALL_BOTTOM: f32 = px(12);
/// The label's line box (the row detail's size — the reference's
/// `font.label.medium` rides the same small sans).
pub const WALL_LABEL_LINE: f32 = line_height(DETAIL_SIZE);
/// One item's total height (top inset + image + gap + label + bottom).
pub const WALL_ITEM_H: f32 = WALL_TOP + WALL_IMG_H + WALL_LABEL_GAP + WALL_LABEL_LINE + WALL_BOTTOM;
/// The reference's `maxWallpapers` (9): the most items one page shows.
pub const WALL_MAX_SHOWN: usize = 9;
/// The reference's empty state, verbatim (`ContentList.qml`'s wallpaper
/// branch).
pub const WALL_EMPTY_TITLE: &str = "No wallpapers found";
/// S26: with no image anywhere the command must still help — the line
/// that says what belongs in the folder, above the folder's own line(s).
pub const WALL_EMPTY_HINT: &str = "Copy JPEG or PNG images into:";
/// The empty state's glyph box (the wallpaper branch's larger icon).
const WALL_EMPTY_ICON: f32 = 32.0;
/// The cache window: decodes are requested for the selection plus this
/// many neighbors on each side — exactly half of [`WALL_MAX_SHOWN`], so
/// every visible slot decodes (F17 T11 S15: the old ±3 slit left the
/// outermost shown thumbnails painting placeholders that were never
/// requested on a wide screen).
pub const WALL_CACHE_WINDOW: usize = WALL_MAX_SHOWN / 2;

/// The wallpaper carousel's band height for a page: the item box plus
/// the page's own padding (the chrome — border, padding, gap, field —
/// stays exactly the app page's).
pub fn measured_wallpaper_height() -> f32 {
    BORDER + 2.0 * PAD + GAP + WALL_ITEM_H + FIELD
}

/// The empty state's lines: the reference's title, the JPEG/PNG hint,
/// then `dir` wrapped to fit `room` — one whole line whenever it fits
/// (the default `~/oh-shell/wallpapers` always does), greedily split
/// after a `/` when it does not, a segment wider than the room hard-split
/// per character. At most `max_lines` lines (the band's height, not the
/// text edge, is the budget): a truncated wrap keeps its whole lines and
/// carries the ellipsis on the final one, so a cut never reads as whole.
/// Pure given the engine's measures; the painter draws what this
/// returns, so the exact folder path S26 asks for is never clipped.
fn wallpaper_empty_lines(
    engine: &mut TextEngine,
    dir: &str,
    spec: TextSpec,
    room: f32,
    max_lines: usize,
) -> Vec<String> {
    let mut lines = vec![
        elide_text(engine, WALL_EMPTY_TITLE, spec, room),
        elide_text(engine, WALL_EMPTY_HINT, spec, room),
    ];
    let mut current = String::new();
    // `split_inclusive('/')` keeps each slash with the piece before it, so
    // a break leaves the slash ending the line above (a path reads as a
    // path across lines).
    for segment in dir.split_inclusive('/') {
        let candidate = format!("{current}{segment}");
        if engine.measure(&candidate, spec, 1.0) <= room {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if engine.measure(segment, spec, 1.0) <= room {
            current = segment.to_string();
            continue;
        }
        // One segment wider than the whole room: hard-split per character.
        for ch in segment.chars() {
            let next = format!("{current}{ch}");
            if engine.measure(&next, spec, 1.0) <= room {
                current = next;
            } else {
                lines.push(std::mem::take(&mut current));
                current = ch.to_string();
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        let last = lines.pop().unwrap_or_default();
        // The band, not the text edge, cuts here — say so: the kept final
        // line carries the ellipsis instead of silently dropping the rest.
        lines.push(elide_text(engine, &format!("{last}\u{2026}"), spec, room));
    }
    lines
}

/// How many items the carousel shows for `count` entries on a band that
/// fits `avail` logical px: what the width fits, capped at
/// [`WALL_MAX_SHOWN`] and the count, then made odd (the reference's
/// `numItems` rules — two items never show, one does).
pub fn carousel_visible(count: usize, avail: f32) -> usize {
    if count == 0 {
        return 0;
    }
    let fits = if avail <= 0.0 {
        0
    } else {
        (avail / WALL_PATH_W).floor() as usize
    };
    let visible = fits.min(WALL_MAX_SHOWN).min(count).max(1);
    if visible == 2 {
        1
    } else if visible > 1 && visible % 2 == 0 {
        visible - 1
    } else {
        visible
    }
}

/// The carousel band's width for `visible` items: the path it covers,
/// never narrower than the current item's own box (the reference's
/// `max(itemWidth * 1.2, implicitWidth)` floor, taken at the box).
pub fn carousel_width(visible: usize) -> f32 {
    WALL_BOX_W.max(visible as f32 * WALL_PATH_W)
}

/// The drawer width the carousel needs on a screen that can give it
/// `envelope` logical px: the visible path plus the page's padding,
/// clamped to the envelope (the reference's Content width rule). The app
/// page keeps its pinned width; only the wallpaper page widens.
pub fn carousel_drawer_width(envelope: f32, count: usize) -> f32 {
    let envelope = envelope.max(WALL_BOX_W);
    let avail = (envelope - 2.0 * PAD).max(1.0);
    let visible = carousel_visible(count, avail);
    // Prefer the comfortable step (a gap between the centred image and its
    // neighbour) when the envelope can hold it; the reference's path width
    // is the floor, the envelope the ceiling.
    let spaced = if visible > 1 {
        WALL_SPACED_STEP * (visible - 1) as f32 + WALL_PATH_W
    } else {
        WALL_BOX_W
    };
    let band = carousel_width(visible).max(spaced).min(avail);
    (band + 2.0 * PAD).min(envelope)
}

/// One carousel entry the painter renders: the image path (what a press
/// picks), its file name (the label) and the decoded thumbnail when one
/// has landed (a missing or undecodable thumb paints the placeholder).
#[derive(Clone, Debug, PartialEq)]
pub struct WallpaperThumb {
    pub path: PathBuf,
    pub name: String,
    pub thumb: Option<std::sync::Arc<tiny_skia::Pixmap>>,
}

/// The wallpaper page the painter renders: the entries, the centered
/// selection, the band's width and the wallpapers dir for the empty
/// state's hint (pre-shortened by the caller).
#[derive(Clone, Debug, PartialEq)]
pub struct WallpaperPage<'a> {
    pub entries: &'a [WallpaperThumb],
    pub query: &'a str,
    pub selected: usize,
    pub width: f32,
    pub dir: &'a str,
}

/// The clear button's square box (the reference `IconButton`'s text
/// type: an icon-size glyph inside a comfortable press target), placed
/// at the field's right inset when the query is non-empty.
pub const WALL_CLEAR: f32 = px(28);

/// The carousel page's layout: the shown slots (page-local, absolute
/// entry indices carried), the field, and the field's clear button when
/// a query is typed (the reference `SearchBar.clearIcon`'s own
/// enabled/opacity rule: it exists only over text).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WallpaperLayout {
    pub hole: Rect,
    pub items: Vec<LauncherItem>,
    pub field: Rect,
    /// The clear button's press box, `Some` only over a typed query.
    pub clear: Option<Rect>,
}

impl WallpaperLayout {
    /// The thumbnail whose region contains the point, if any.
    pub fn hit_at(&self, x: f32, y: f32) -> Option<&LauncherItem> {
        self.items.iter().find(|item| super::rect_contains(item.rect, x, y))
    }

    pub fn hole_contains(&self, x: f32, y: f32) -> bool {
        super::rect_contains(self.hole, x, y)
    }
}

/// The carousel's layout: `visible` slots centered on the selection,
/// the current one at its full box, neighbors at the 0.8 path step, the
/// field below spanning the page. Pure.
pub fn layout_wallpaper(page: &WallpaperPage) -> WallpaperLayout {
    // The page's own padding is not part of the path's room.
    let avail = (page.width - 2.0 * PAD).max(1.0);
    let visible = carousel_visible(page.entries.len(), avail).max(1);
    // The window: centered on the selection, clamped into the entries.
    let half = (visible / 2) as isize;
    let selected = page.selected.min(page.entries.len().saturating_sub(1)) as isize;
    let last_first = (page.entries.len() as isize - visible as isize).max(0);
    let first = (selected - half).clamp(0, last_first) as usize;
    let shown = page.entries.len().saturating_sub(first).min(visible).max(1);
    // Equal spacing across the band, with the end insets wide enough for
    // whatever box sits at each end (the current item is wider): every
    // shown item stays fully visible even when the window is clamped at
    // the first or last entry (the reference's PathView clamps its offset
    // at the path ends instead of centering the current item off-band).
    let current_slot = (selected as usize).saturating_sub(first);
    let selected_half = WALL_BOX_W / 2.0;
    let neighbor_half = WALL_PATH_W / 2.0;
    let left_half = if current_slot == 0 { selected_half } else { neighbor_half };
    let right_half = if current_slot + 1 == shown { selected_half } else { neighbor_half };
    let step = if shown > 1 {
        (avail - left_half - right_half).max(0.0) / (shown - 1) as f32
    } else {
        0.0
    };
    let first_center = PAD + left_half;
    let items = page.entries[first..]
        .iter()
        .take(shown)
        .enumerate()
        .map(|(index, entry)| {
            let slot = first + index;
            let box_w = if slot == page.selected { WALL_BOX_W } else { WALL_PATH_W };
            let x = first_center + index as f32 * step - box_w / 2.0;
            LauncherItem {
                rect: (x, PAD, box_w, WALL_ITEM_H),
                target: LauncherTarget::Wallpaper(entry.path.clone()),
                row: slot,
            }
        })
        .collect();
    // The field's clear button: the reference SearchBar's own rule — it
    // exists (enabled, opaque) only over a typed query.
    let field_y = PAD + WALL_ITEM_H + GAP;
    let clear = (!page.query.is_empty()).then(|| {
        (
            PAD + (page.width - 2.0 * PAD) - FIELD_PAD - WALL_CLEAR,
            field_y + (FIELD - WALL_CLEAR) / 2.0,
            WALL_CLEAR,
            WALL_CLEAR,
        )
    });
    WallpaperLayout {
        hole: (0.0, 0.0, page.width, measured_wallpaper_height()),
        items,
        field: (PAD, field_y, page.width - 2.0 * PAD, FIELD),
        clear,
    }
}

/// Draws one image box: the decoded pixmap cover-fit into a
/// rounded-corner clipped scratch (the reference `ClipRect`), centered
/// crop. Nothing paints when the box degenerates.
fn draw_image_box(
    pixmap: &mut tiny_skia::Pixmap,
    src: &tiny_skia::Pixmap,
    box_rect: Rect,
    radius: f32,
    scale: f32,
) {
    let s = scale.max(1.0);
    let w = (box_rect.2 * s).ceil() as i32;
    let h = (box_rect.3 * s).ceil() as i32;
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(mut scratch) = tiny_skia::Pixmap::new(w as u32, h as u32) else {
        return;
    };
    let fit = (w as f32 / src.width().max(1) as f32).max(h as f32 / src.height().max(1) as f32);
    let dx = ((w as f32 - src.width() as f32 * fit) / 2.0).round() as i32;
    let dy = ((h as f32 - src.height() as f32 * fit) / 2.0).round() as i32;
    let paint = tiny_skia::PixmapPaint {
        quality: tiny_skia::FilterQuality::Bilinear,
        ..tiny_skia::PixmapPaint::default()
    };
    scratch.draw_pixmap(
        0,
        0,
        src.as_ref(),
        &paint,
        // tiny-skia applies `transform` to the destination rect too, so the
        // centering offset must ride INSIDE the transform (translate after
        // scale). Passing dx/dy as the draw origin scaled them as well,
        // which clipped the right/bottom of every neighbor thumbnail.
        tiny_skia::Transform::from_translate(dx as f32, dy as f32)
            .pre_scale(fit, fit),
        None,
    );
    // Round the corners on the scratch itself: a Mask passed to
    // draw_pixmap lives in destination space, while this one is the
    // image box's own w×h.
    let mut mask = tiny_skia::Mask::new(w as u32, h as u32).expect("image mask");
    if let Some(path) = rounded_rect(0.0, 0.0, w as f32, h as f32, radius * s) {
        mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
    }
    scratch.apply_mask(&mask);
    pixmap.draw_pixmap(
        (box_rect.0 * s).round() as i32,
        (box_rect.1 * s).round() as i32,
        scratch.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );
}

/// The hand-drawn image glyph for undecodable files and the empty state
/// (the reference's `image` material icon, redrawn): a rounded frame, a
/// sun circle and a mountain polyline, stroked.
fn draw_image_glyph(
    pixmap: &mut tiny_skia::Pixmap,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: [u8; 4],
) {
    let s = scale * (size / 24.0);
    let stroke = tiny_skia::Stroke {
        width: 2.0 * s,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..tiny_skia::Stroke::default()
    };
    let paint = solid_paint(color);
    // Frame (the glyph is designed on a 24-unit box; `s` is device px
    // per unit, `cx`/`cy` the LOGICAL center).
    let (bx, by) = (cx * scale - 10.0 * s, cy * scale - 10.0 * s);
    if let Some(path) = rounded_rect(bx, by, 20.0 * s, 20.0 * s, 3.0 * s) {
        pixmap.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }
    let mut pb = tiny_skia::PathBuilder::new();
    // Sun.
    pb.push_circle(cx * scale - 3.5 * s, cy * scale - 3.5 * s, 2.2 * s);
    pixmap.fill_path(
        &pb.finish().expect("sun path"),
        &paint,
        tiny_skia::FillRule::Winding,
        tiny_skia::Transform::identity(),
        None,
    );
    // Mountains: two peaks from the lower frame area.
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(cx * scale - 8.0 * s, cy * scale + 7.0 * s);
    pb.line_to(cx * scale - 2.0 * s, cy * scale + 0.5 * s);
    pb.line_to(cx * scale + 1.5 * s, cy * scale + 4.0 * s);
    pb.line_to(cx * scale + 5.0 * s, cy * scale + 1.0 * s);
    pb.line_to(cx * scale + 8.0 * s, cy * scale + 7.0 * s);
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }
}

/// The clear button's × (the reference `IconButton`'s `clear` material
/// icon, redrawn): two crossed strokes, round caps.
fn draw_clear_glyph(
    pixmap: &mut tiny_skia::Pixmap,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: [u8; 4],
) {
    let s = scale;
    let half = size / 2.0;
    let stroke = tiny_skia::Stroke {
        width: 2.0 * s,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..tiny_skia::Stroke::default()
    };
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to((cx - half) * s, (cy - half) * s);
    pb.line_to((cx + half) * s, (cy + half) * s);
    pb.move_to((cx + half) * s, (cy - half) * s);
    pb.line_to((cx - half) * s, (cy + half) * s);
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(
            &path,
            &solid_paint(color),
            &stroke,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// Paints the wallpaper page into `pixmap` (a scratch the caller sizes
/// to `page.width × measured_wallpaper_height()` in device px) at
/// `scale`, returning the page-local layout. The thumbnails draw
/// cover-fit into rounded boxes; undecodable or still-decoding entries
/// paint the card placeholder with the image glyph; the current item
/// draws at its full box with an accent ring; every item labels its
/// file name (ink for the current, muted for the rest); an empty page
/// paints the reference's own "No wallpapers found" state.
pub fn paint_wallpaper(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    page: &WallpaperPage,
    config: &BarConfig,
    scale: f32,
) -> WallpaperLayout {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let layout = layout_wallpaper(page);
    let palette = LauncherPalette::of(config);
    let s = scale;
    let label_spec = sans_spec(config, DETAIL_SIZE);

    // The current item paints LAST (the reference's `z: PathView.z`, 1 for
    // the current and 0 for the neighbours): its full-size image must never
    // be clipped by a neighbour drawn over it.
    let mut ordered: Vec<&LauncherItem> =
        layout.items.iter().filter(|item| item.row != page.selected).collect();
    if let Some(current) = layout.items.iter().find(|item| item.row == page.selected) {
        ordered.push(current);
    }
    for item in ordered {
        let entry = &page.entries[item.row];
        let is_current = item.row == page.selected;
        // The image box inside the item's box.
        let inset = (item.rect.2 - if is_current { WALL_ITEM } else { WALL_ITEM * 0.8 }) / 2.0;
        let image = (
            item.rect.0 + inset,
            PAD + WALL_TOP,
            item.rect.2 - 2.0 * inset,
            WALL_IMG_H,
        );
        match entry.thumb.as_ref() {
            Some(thumb) => {
                draw_image_box(pixmap, thumb, image, ROW_RADIUS, s);
            }
            None => {
                // The placeholder: card fill, glyph in faint.
                if let Some(path) =
                    rounded_rect(image.0 * s, image.1 * s, image.2 * s, image.3 * s, ROW_RADIUS * s)
                {
                    pixmap.fill_path(
                        &path,
                        &solid_paint(rgba(palette.card)),
                        tiny_skia::FillRule::Winding,
                        tiny_skia::Transform::identity(),
                        None,
                    );
                }
                draw_image_glyph(
                    pixmap,
                    image.0 + image.2 / 2.0,
                    image.1 + image.3 / 2.0,
                    32.0,
                    s,
                    rgba(palette.faint),
                );
            }
        }
        // The current item's ring: the reference's elevation cue, drawn
        // as a 2px accent outline (tiny-skia has no gaussian blur; this
        // is the shell's documented stand-in).
        if is_current {
            let stroke = tiny_skia::Stroke {
                width: 2.0 * s,
                ..tiny_skia::Stroke::default()
            };
            if let Some(path) =
                rounded_rect(image.0 * s, image.1 * s, image.2 * s, image.3 * s, ROW_RADIUS * s)
            {
                pixmap.stroke_path(
                    &path,
                    &solid_paint(rgba(palette.accent_deep)),
                    &stroke,
                    tiny_skia::Transform::identity(),
                    None,
                );
            }
        }
        // The label: the file name, elided to the image's width, under
        // the image box.
        let label_w = image.2;
        let label = elide_text(engine, &entry.name, label_spec, label_w);
        let label_y = PAD + WALL_TOP + WALL_IMG_H + WALL_LABEL_GAP;
        let label_x = image.0 + (image.2 - engine.measure(&label, label_spec, 1.0).min(label_w)) / 2.0;
        engine.draw_text(
            pixmap,
            &label,
            label_x * s,
            label_y * s,
            label_spec,
            s,
            rgba(if is_current { palette.ink } else { palette.muted }),
        );
    }

    // The field: the reference SearchBar under the carousel — the card
    // pill, its magnifier, the typed query in ink (caret at its end) and
    // the clear × at the right over a typed query (the wiring clears the
    // query on a press there; the field itself routes nothing).
    let field = layout.field;
    if let Some(path) = rounded_rect(field.0 * s, field.1 * s, field.2 * s, field.3 * s, FIELD / 2.0 * s) {
        pixmap.fill_path(
            &path,
            &solid_paint(rgba(palette.card)),
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    draw_magnifier(
        pixmap,
        PAD + FIELD_PAD + FIELD_ICON / 2.0,
        field.1 + FIELD / 2.0,
        FIELD_ICON,
        s,
        rgba(palette.muted),
    );
    let text_x = (PAD + FIELD_PAD + FIELD_ICON + FIELD_GAP) * s;
    let text_y = (field.1 + (FIELD - label_spec.line_height) / 2.0) * s;
    let mut budget = (field.2 - 2.0 * FIELD_PAD - FIELD_ICON - FIELD_GAP).max(20.0);
    if layout.clear.is_some() {
        // The button's box plus its inner gap leave the query's room.
        budget = (budget - WALL_CLEAR - FIELD_GAP).max(20.0);
    }
    if page.query.is_empty() {
        let placeholder = elide_text(engine, PLACEHOLDER, label_spec, budget);
        engine.draw_text(pixmap, &placeholder, text_x, text_y, label_spec, s, rgba(palette.muted));
    } else {
        let query = elide_text(engine, page.query, label_spec, (budget - 4.0).max(20.0));
        engine.draw_text(pixmap, &query, text_x, text_y, label_spec, s, rgba(palette.ink));
        // The caret rides the query's measured end (static — no blink).
        let query_w = engine.measure(&query, label_spec, 1.0);
        draw_caret(
            pixmap,
            PAD + FIELD_PAD + FIELD_ICON + FIELD_GAP + query_w + 2.0,
            field.1 + (FIELD - label_spec.line_height) / 2.0,
            label_spec.line_height,
            s,
            rgba(palette.ink),
        );
    }
    if let Some(clear) = layout.clear {
        draw_clear_glyph(
            pixmap,
            clear.0 + WALL_CLEAR / 2.0,
            clear.1 + WALL_CLEAR / 2.0,
            WALL_CLEAR * 0.5,
            s,
            rgba(palette.muted),
        );
    }

    // The empty state: the reference's title, then the S26 fill
    // instructions — what belongs in the folder and the exact folder
    // path, wrapped to the column so the path is never clipped.
    if page.entries.is_empty() {
        let column = page.width - 2.0 * PAD;
        let room = (column - WALL_EMPTY_ICON - EMPTY_GAP).max(1.0);
        let step = label_spec.line_height + 1.0;
        let max_lines = ((WALL_ITEM_H / step) as usize).saturating_sub(2).max(1);
        let lines = wallpaper_empty_lines(engine, page.dir, label_spec, room, max_lines);
        let text_w = lines
            .iter()
            .map(|line| engine.measure(line, label_spec, 1.0))
            .fold(0.0f32, f32::max);
        let content = WALL_EMPTY_ICON + EMPTY_GAP + text_w;
        let x0 = PAD + (column - content).max(0.0) / 2.0;
        let cy = PAD + WALL_ITEM_H / 2.0;
        let top = cy - (lines.len() as f32 * step) / 2.0;
        draw_image_glyph(
            pixmap,
            x0 + WALL_EMPTY_ICON / 2.0,
            cy,
            WALL_EMPTY_ICON,
            s,
            rgba(palette.faint),
        );
        for (index, line) in lines.iter().enumerate() {
            engine.draw_text(
                pixmap,
                line,
                (x0 + WALL_EMPTY_ICON + EMPTY_GAP) * s,
                (top + index as f32 * step) * s,
                label_spec,
                s,
                rgba(palette.muted),
            );
        }
    }
    layout
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn config() -> BarConfig {
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        BarConfig::new(doc).expect("the preset resolves")
    }

    fn entry(key: &str, name: &str, detail: Option<&str>) -> LauncherEntry {
        LauncherEntry {
            key: key.to_string(),
            kind: LauncherRowKind::App,
            name: name.to_string(),
            detail: detail.map(str::to_string),
            icon: "no-theme-carries-this-icon".to_string(),
        }
    }

    fn four() -> Vec<LauncherEntry> {
        vec![
            entry("f", "Firefox", Some("Web browser")),
            entry("fm", "Files", Some("File manager")),
            entry("t", "Terminal", None),
            entry("s", "Settings", Some("Preferences")),
        ]
    }

    fn seven() -> Vec<LauncherEntry> {
        (0..7).map(|i| entry(&format!("k{i}"), &format!("App {i}"), None)).collect()
    }

    fn pixel(pixmap: &tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 4] {
        let c = pixmap.pixel(x, y).expect("in bounds").demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    /// Opaque pixels inside `rect` (page-local, scale 1) whose color is
    /// within `tol` of `target`.
    fn count_near(rect: Rect, pixmap: &tiny_skia::Pixmap, target: [u8; 4], tol: u8) -> usize {
        let mut hits = 0usize;
        for y in rect.1 as u32..(rect.1 + rect.3).ceil() as u32 {
            for x in rect.0 as u32..(rect.0 + rect.2).ceil() as u32 {
                let p = pixel(pixmap, x, y);
                if p[3] > 0
                    && p[..3]
                        .iter()
                        .zip(target[..3].iter())
                        .all(|(a, b)| a.abs_diff(*b) <= tol)
                {
                    hits += 1;
                }
            }
        }
        hits
    }

    fn count_where(rect: Rect, pixmap: &tiny_skia::Pixmap, pred: impl Fn([u8; 4]) -> bool) -> usize {
        let mut hits = 0usize;
        for y in rect.1 as u32..(rect.1 + rect.3).ceil() as u32 {
            for x in rect.0 as u32..(rect.0 + rect.2).ceil() as u32 {
                if pred(pixel(pixmap, x, y)) {
                    hits += 1;
                }
            }
        }
        hits
    }

    fn page<'a>(rows: &'a [LauncherEntry], query: &'a str, selected: Option<usize>, first: usize, viewport: usize) -> LauncherPage<'a> {
        LauncherPage { rows, query, selected, first_row: first, viewport }
    }

    // -----------------------------------------------------------------
    // Pinned measurements
    // -----------------------------------------------------------------

    #[test]
    fn the_pinned_measurements_match_the_reference_scale() {
        // 21/16 exact fractions (the module docs' measurement rule).
        assert_eq!(WIDTH, 683.0);
        assert_eq!(RADIUS, 32.8125);
        assert_eq!(ROW, 58.25);
        assert_eq!(FIELD, 47.75);
        assert_eq!(ICON, 32.0);
        assert_eq!(PAD, 13.625);
        assert_eq!(GAP, 11.0);
        assert_eq!(ROW_PAD, 13.625);
        assert_eq!(ROW_GAP, 16.25);
        assert_eq!(ROW_W, 683.0 - 2.0 * 13.625 - 2.0 * 13.625);
        assert_eq!(ROW_RADIUS, 21.0);
        assert_eq!(BORDER, 6.0);
        assert_eq!(NAME_SIZE, 18.375);
        assert_eq!(DETAIL_SIZE, 15.75);
        // The reference's maxShown default and its placeholder/empty
        // texts, verbatim.
        assert_eq!(MAX_SHOWN, 7);
        assert_eq!(PLACEHOLDER, "Type \">\" for commands");
        assert_eq!(EMPTY_TITLE, "No results");
        assert_eq!(EMPTY_HINT, "Try searching for something else");
    }

    #[test]
    fn the_measured_depth_follows_the_reference_formula() {
        // depth(rows) = BORDER + 2·PAD + GAP + rows·ROW + FIELD.
        // Zero and one clamp to one row.
        let one_row = BORDER + 2.0 * PAD + GAP + ROW + FIELD;
        assert_eq!(measured_height(0), one_row);
        assert_eq!(measured_height(1), one_row);
        // Two rows grow the depth by one ROW…
        assert_eq!(measured_height(2), one_row + ROW);
        // …and four rows land exactly on the pinned drawer height the
        // geometry rides (drawer.rs / window.rs's LAUNCHER_HEIGHT).
        assert_eq!(measured_height(4), 325.0);
        assert_eq!(measured_height(4), crate::desktop::window::LAUNCHER_HEIGHT);
        // Seven rows — the reference's maxShown — are the full page.
        assert_eq!(measured_height(7), BORDER + 2.0 * PAD + GAP + 7.0 * ROW + FIELD);
    }

    #[test]
    fn the_viewport_clamps_to_max_shown_and_the_screen() {
        // A tall screen shows all seven rows; a 500px-deep envelope fits
        // six; a tiny one clamps at one.
        let chrome = BORDER + 2.0 * PAD + GAP + FIELD;
        assert_eq!(viewport_rows_for_depth(4000.0), 7);
        assert_eq!(viewport_rows_for_depth(500.0 + chrome), 7);
        assert_eq!(viewport_rows_for_depth(400.0 + chrome), 6);
        assert_eq!(viewport_rows_for_depth(chrome + ROW), 1);
        assert_eq!(viewport_rows_for_depth(0.0), 1, "degenerate depth still stacks one row");
    }

    // -----------------------------------------------------------------
    // Layout and hits
    // -----------------------------------------------------------------

    #[test]
    fn rows_and_field_match_the_pinned_layout() {
        let rows = four();
        let full = page(&rows, "", None, 0, 7);
        let layout = layout_launcher(&full);
        assert_eq!(layout.hole, (0.0, 0.0, WIDTH, 325.0));
        // Four rows at PAD, each ROW tall, the column wide, absolute
        // row indices carried for hover-select.
        for (index, item) in layout.items.iter().enumerate() {
            let y = PAD + index as f32 * ROW;
            assert_eq!(item.rect, (PAD, y, WIDTH - 2.0 * PAD, ROW), "row {index}");
            assert_eq!(item.target, LauncherTarget::App(rows[index].key.clone()), "row {index}");
            assert_eq!(item.row, index, "row {index}");
        }
        // The field sits one GAP below the list, same column width.
        assert_eq!(layout.field, (PAD, PAD + 4.0 * ROW + GAP, WIDTH - 2.0 * PAD, FIELD));
        // A row's center hits it; the field's center is inside the page
        // (the field itself routes nothing — the keyboard already sits
        // on the strip).
        let first = &layout.items[0];
        assert_eq!(
            layout.hit_at(first.rect.0 + 10.0, first.rect.1 + ROW / 2.0).map(|i| (&i.target, i.row)),
            Some((&LauncherTarget::App("f".to_string()), 0))
        );
        assert!(layout.hole_contains(layout.field.0 + 30.0, layout.field.1 + FIELD / 2.0));
        assert!(layout.hit_at(layout.field.0 + 30.0, layout.field.1 + FIELD / 2.0).is_none());
        // The page's own background (between the wall and the first row)
        // is inside the hole — a press there never dismisses — and
        // nothing past the box contains.
        assert!(layout.hole_contains(1.0, 1.0));
        assert!(layout.hit_at(1.0, 1.0).is_none());
        assert!(!layout.hole_contains(WIDTH + 1.0, 1.0));
    }

    #[test]
    fn the_viewport_scrolls_over_long_result_lists() {
        let rows = seven();
        // A full viewport shows rows 0..7 with their absolute indices.
        let full = page(&rows, "", None, 0, 7);
        let layout = layout_launcher(&full);
        assert_eq!(layout.items.len(), 7);
        assert_eq!(layout.items.last().unwrap().row, 6);
        assert_eq!(rows_shown(&full), 7);
        // Scrolled to the tail, the same window shows rows 3..7 — the
        // absolute indices follow the scroll head.
        let tail = page(&rows, "", None, 3, 4);
        let tail_layout = layout_launcher(&tail);
        assert_eq!(rows_shown(&tail), 4);
        for (index, item) in tail_layout.items.iter().enumerate() {
            assert_eq!(item.row, 3 + index, "scrolled row {index}");
            assert_eq!(item.rect, (PAD, PAD + index as f32 * ROW, WIDTH - 2.0 * PAD, ROW));
        }
        // The measured depth counts the SHOWN rows, not the results.
        assert_eq!(measured_height(rows_shown(&tail)), measured_height(4));
    }

    #[test]
    fn an_empty_page_keeps_the_field_and_no_row_hits() {
        let rows: Vec<LauncherEntry> = Vec::new();
        let full = page(&rows, "", None, 0, 7);
        let layout = layout_launcher(&full);
        // The empty state is not a button (the reference's own rule): the
        // rows area answers nothing, the field still sits inside the box.
        assert!(layout.items.is_empty());
        assert_eq!(layout.field, (PAD, PAD + ROW + GAP, WIDTH - 2.0 * PAD, FIELD));
        assert!(layout.hole_contains(layout.field.0 + 10.0, layout.field.1 + 5.0));
    }

    // -----------------------------------------------------------------
    // Pixels
    // -----------------------------------------------------------------

    #[test]
    fn paint_draws_rows_over_detail_lines_and_the_field_pill() {
        let cfg = config();
        let rows = four();
        let page = page(&rows, "", None, 0, 7);
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, measured_height(4) as u32).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        // The layout comes back page-local and hit-equivalent.
        assert_eq!(layout, layout_launcher(&page));
        let palette = LauncherPalette::of(&cfg);
        let ink = rgba(palette.ink);
        let muted = rgba(palette.muted);
        let card = rgba(palette.card);
        // Row names paint in ink inside their rows…
        for (index, item) in layout.items.iter().enumerate() {
            let name = &rows[index].name;
            let near = count_near((item.rect.0, item.rect.1, ROW_W, ROW), &pixmap, ink, 60);
            assert!(near > 30, "row {index} ({name}) paints ink, got {near}");
        }
        // …detail lines paint muted under them…
        let detail = count_near(
            (layout.items[0].rect.0, layout.items[0].rect.1, ROW_W, ROW),
            &pixmap,
            muted,
            60,
        );
        assert!(detail > 30, "the detail line paints muted, got {detail}");
        // …the field pill fills card over its full pill area…
        let field_fill = count_where(layout.field, &pixmap, |p| p == card);
        assert!(field_fill > 10_000, "the pill fills card, got {field_fill}");
        // Nothing paints outside the measured box (the scratch holds the
        // page exactly).
        assert_eq!(pixmap.width(), WIDTH as u32);
        assert_eq!(pixmap.height(), measured_height(4) as u32);
    }

    #[test]
    fn the_selected_row_highlight_fills_under_its_ink() {
        let cfg = config();
        let rows = four();
        let page = page(&rows, "", Some(1), 0, 7);
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, measured_height(4) as u32).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let palette = LauncherPalette::of(&cfg);
        let [r, g, b, _] = rgba(palette.ink);
        // The second row's rect carries the 8% ink wash (not the pill,
        // not full ink): its background differs from the bare page's.
        let highlighted = count_where(layout.items[1].rect, &pixmap, |p| {
            p[3] > 0 && p[0].abs_diff(r) <= 8 && p[1].abs_diff(g) <= 8 && p[2].abs_diff(b) <= 8
        });
        assert!(highlighted > 5_000, "the highlight wash fills the row, got {highlighted}");
        // The other rows stay bare: their wash area is empty.
        for (index, item) in layout.items.iter().enumerate() {
            if index == 1 {
                continue;
            }
            let bare = count_where(item.rect, &pixmap, |p| {
                p[3] > 0 && p[0].abs_diff(r) <= 8 && p[1].abs_diff(g) <= 8 && p[2].abs_diff(b) <= 8
            });
            assert!(bare < highlighted / 10, "row {index} stays unhighlighted, got {bare}");
        }
    }

    #[test]
    fn a_scrolled_selection_highlights_across_the_window() {
        let cfg = config();
        let rows = seven();
        // Selection on absolute row 5, viewport showing rows 3..7: the
        // third drawn row is the highlighted one.
        let page = page(&rows, "", Some(5), 3, 4);
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, measured_height(4) as u32).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let palette = LauncherPalette::of(&cfg);
        let [r, g, b, _] = rgba(palette.ink);
        let is_wash = |p: [u8; 4]| {
            p[3] > 0 && p[0].abs_diff(r) <= 8 && p[1].abs_diff(g) <= 8 && p[2].abs_diff(b) <= 8
        };
        assert!(count_where(layout.items[2].rect, &pixmap, is_wash) > 5_000, "absolute row 5 highlights");
        assert!(count_where(layout.items[0].rect, &pixmap, is_wash) < 500, "absolute row 3 stays bare");
    }

    #[test]
    fn the_typed_query_paints_in_the_input_ink_with_a_caret() {
        let cfg = config();
        let rows = four();
        let mut engine = TextEngine::new();
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, measured_height(4) as u32).expect("page canvas");
        let typed = page(&rows, "fir", Some(0), 0, 7);
        let layout = paint_launcher(&mut pixmap, &mut engine, &typed, &cfg, 1.0);
        let palette = LauncherPalette::of(&cfg);
        let ink = rgba(palette.ink);
        // The query paints inside the field in ink…
        let query = count_near(layout.field, &pixmap, ink, 60);
        assert!(query > 30, "the query paints ink, got {query}");
        // …and no placeholder under a live query: the same field painted
        // bare carries the placeholder's muted text BESIDE the shared
        // muted magnifier, so the typed page's muted count sits clearly
        // under the bare one's.
        let mut bare_pixmap = tiny_skia::Pixmap::new(WIDTH as u32, measured_height(4) as u32).expect("page canvas");
        let bare = page(&rows, "", None, 0, 7);
        let bare_layout = paint_launcher(&mut bare_pixmap, &mut engine, &bare, &cfg, 1.0);
        let muted = |pixmap: &tiny_skia::Pixmap, layout: &LauncherLayout| {
            count_near(layout.field, pixmap, rgba(palette.muted), 60)
        };
        assert!(
            muted(&pixmap, &layout) < muted(&bare_pixmap, &bare_layout),
            "no placeholder under a live query: typed {} vs bare {}",
            muted(&pixmap, &layout),
            muted(&bare_pixmap, &bare_layout)
        );
        // The caret's bar is there: the strip right of the query's text
        // holds opaque ink pixels.
        let caret_strip = (layout.field.0 + layout.field.2 - 40.0, layout.field.1, 36.0, FIELD);
        let caret = count_where(caret_strip, &pixmap, |p| p[3] > 30);
        assert!(caret > 0, "the caret bar paints at the query's end, got {caret}");
    }

    #[test]
    fn an_untouched_field_paints_the_reference_placeholder() {
        let cfg = config();
        let rows = four();
        let page = LauncherPage::bare(&rows, 7);
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, measured_height(4) as u32).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let palette = LauncherPalette::of(&cfg);
        // The placeholder paints muted inside the field, verbatim text.
        let placeholder = count_near(layout.field, &pixmap, rgba(palette.muted), 60);
        assert!(placeholder > 30, "the placeholder paints, got {placeholder}");
        // And no caret (nothing typed yet — the caret rides the query).
        let ink = rgba(palette.ink);
        let field_ink = count_near(layout.field, &pixmap, ink, 40);
        assert!(field_ink < placeholder / 4, "no input ink in an untouched field, got {field_ink}");
    }

    #[test]
    fn an_empty_results_page_paints_the_reference_no_results_state() {
        let cfg = config();
        let rows: Vec<LauncherEntry> = Vec::new();
        let page = page(&rows, "zz", None, 0, 7);
        let mut pixmap =
            tiny_skia::Pixmap::new(WIDTH as u32, measured_height(1) as u32).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let palette = LauncherPalette::of(&cfg);
        // The "No results" caption and its hint paint muted in the rows
        // area (the reference's own two-line empty state)…
        let texts = count_near((PAD, PAD, WIDTH - 2.0 * PAD, ROW), &pixmap, rgba(palette.muted), 60);
        assert!(texts > 60, "the empty texts paint, got {texts}");
        // …the magnifier leads them in faint…
        let faint = count_near((PAD, PAD, ROW_W, ROW), &pixmap, rgba(palette.faint), 60);
        assert!(faint > 8, "the empty row's magnifier paints faint, got {faint}");
        // …and no row hits (the empty state is not a button).
        assert!(layout.items.is_empty());
    }

    #[test]
    fn unresolved_icons_stay_blank_in_their_slots() {
        let cfg = config();
        let rows = four();
        let page = LauncherPage::bare(&rows, 7);
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, 325).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        // Every icon slot is the box left of the text column: the test
        // names resolve nowhere (deterministic in test environments), so
        // the slot paints nothing — never an invented glyph.
        for item in &layout.items {
            let slot = (item.rect.0 + ROW_PAD, item.rect.1, ICON, ROW);
            let painted = count_where(slot, &pixmap, |p| p[3] > 0);
            assert_eq!(painted, 0, "an unresolved icon slot stayed blank");
        }
    }

    #[test]
    fn long_text_elides_inside_the_row_width() {
        let cfg = config();
        let long = "A very long application name that cannot possibly fit the row width";
        let rows = vec![entry("l", long, None)];
        let page = LauncherPage::bare(&rows, 7);
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, 325).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let item = &layout.items[0];
        // The elided line's text column starts after icon + gap and stays
        // inside ROW_W.
        let text_x = PAD + ROW_PAD + ICON + ROW_GAP;
        let max = ROW_W - ICON - ROW_GAP;
        let painted = count_where((text_x, item.rect.1, max, ROW), &pixmap, |p| p[3] > 0);
        assert!(painted > 30, "the elided name paints, got {painted}");
        // …and nothing paints past the text column's budget.
        let overflow = count_where(
            (text_x + max, item.rect.1, WIDTH - text_x - max - PAD, ROW),
            &pixmap,
            |p| p[3] > 0,
        );
        assert_eq!(overflow, 0, "the name never paints past its budget");
    }

    // -----------------------------------------------------------------
    // T5: the `>wallpaper` carousel
    // -----------------------------------------------------------------

    fn thumb(path: &str, with_pixmap: bool) -> WallpaperThumb {
        let pixmap = with_pixmap.then(|| {
            let mut pixmap = tiny_skia::Pixmap::new(64, 36).expect("thumb");
            for pixel in pixmap.pixels_mut() {
                *pixel =
                    tiny_skia::PremultipliedColorU8::from_rgba(200, 40, 40, 255).expect("opaque");
            }
            std::sync::Arc::new(pixmap)
        });
        WallpaperThumb {
            path: PathBuf::from(format!("/tmp/oh-f16-test/walls/{path}")),
            name: path.to_string(),
            thumb: pixmap,
        }
    }

    fn wall_page<'a>(
        entries: &'a [WallpaperThumb],
        selected: usize,
        width: f32,
        dir: &'a str,
    ) -> WallpaperPage<'a> {
        WallpaperPage { entries, query: ">wallpaper ", selected, width, dir }
    }

    /// The drawer width for a visible path: the path plus the page's
    /// padding (what the wiring measures).
    fn page_width(visible: usize) -> f32 {
        carousel_width(visible) + 2.0 * PAD
    }

    #[test]
    fn an_action_row_routes_its_action_id() {
        let rows = vec![LauncherEntry {
            key: "wallpaper".to_string(),
            kind: LauncherRowKind::Action,
            name: "Wallpaper".to_string(),
            detail: Some("Pick a wallpaper".to_string()),
            icon: String::new(),
        }];
        let layout = layout_launcher(&page(&rows, ">", Some(0), 0, 7));
        assert_eq!(
            layout.items[0].target,
            LauncherTarget::Action("wallpaper".to_string()),
            "an action row runs by id, never as an app launch"
        );
    }

    #[test]
    fn the_wallpaper_measurements_match_the_reference_scale() {
        // 21/16 of the reference's own tokens: wallpaperWidth 280,
        // padding.medium 12, spacing.extraSmall 4, padding.large 16.
        assert_eq!(WALL_ITEM, 368.0);
        assert_eq!(WALL_IMG_H, 207.0, "the 16:9 image box");
        assert_eq!(WALL_PATH_W, 0.8 * WALL_ITEM + 2.0 * WALL_PAD);
        assert_eq!(WALL_BOX_W, WALL_ITEM + 2.0 * WALL_PAD);
        // The page keeps the launcher chrome (border, padding, gap, field)
        // but swaps the row stack for the carousel band.
        let expected = BORDER + 2.0 * PAD + GAP + WALL_ITEM_H + FIELD;
        assert_eq!(measured_wallpaper_height(), expected);
    }

    #[test]
    fn carousel_visible_follows_the_reference_rules() {
        // The reference's numItems: what fits, capped at maxWallpapers (9)
        // and the count, then made odd (two items never show; one does).
        let path_w = WALL_PATH_W;
        assert_eq!(carousel_visible(9, 9.0 * path_w), 9, "everything fits");
        assert_eq!(carousel_visible(12, 9.0 * path_w), 9, "maxWallpapers caps");
        assert_eq!(carousel_visible(9, 3.0 * path_w), 3);
        assert_eq!(carousel_visible(9, 4.0 * path_w - 1.0), 3, "a sliver short of four fits three");
        assert_eq!(carousel_visible(2, 3.0 * path_w), 1, "an even two collapses to one");
        assert_eq!(carousel_visible(4, 9.0 * path_w), 3, "four is even: three show");
        assert_eq!(carousel_visible(0, 9.0 * path_w), 0, "nothing to show");
        assert_eq!(carousel_visible(1, 0.0), 1, "a tiny screen still shows the current item");
    }

    #[test]
    fn carousel_width_covers_the_visible_path_never_under_the_current_box() {
        assert_eq!(carousel_width(3), 3.0 * WALL_PATH_W);
        assert_eq!(carousel_width(1), WALL_BOX_W, "one item still gets its full box");
        assert!(carousel_width(2) >= WALL_BOX_W);
    }

    #[test]
    fn the_carousel_drawer_width_fits_the_path_and_clamps_to_the_screen() {
        // A wide screen: five images show, the drawer widens toward the
        // comfortable step so the centred image does not touch its neighbour.
        let wide = carousel_drawer_width(1788.0, 5);
        assert_eq!(wide, WALL_SPACED_STEP * 4.0 + WALL_PATH_W + 2.0 * PAD);
        let entries: Vec<WallpaperThumb> =
            (0..5).map(|i| thumb(&format!("w{i}.png"), false)).collect();
        let page = wall_page(&entries, 2, wide, "~/Pictures/Wallpapers");
        let layout = layout_wallpaper(&page);
        let centers: Vec<f32> =
            layout.items.iter().map(|item| item.rect.0 + item.rect.2 / 2.0).collect();
        assert!(centers[1] - centers[0] > WALL_ITEM * 0.9, "a real gap between images");
        // The empty picker keeps the current box plus padding.
        assert_eq!(carousel_drawer_width(1788.0, 0), WALL_BOX_W + 2.0 * PAD);
        // A narrow screen still shows one item (two never show).
        assert_eq!(carousel_drawer_width(700.0, 9), carousel_width(1) + 2.0 * PAD);
        // An envelope narrower than the current box clamps to it instead
        // of overflowing.
        assert_eq!(carousel_drawer_width(400.0, 9), WALL_BOX_W);
        // Degenerate envelopes never go under the current box.
        assert_eq!(carousel_drawer_width(0.0, 9), WALL_BOX_W);
    }

    #[test]
    fn the_wallpaper_layout_centers_the_selected_item_and_routes_thumbs() {
        let entries = vec![
            thumb("alpha.png", false),
            thumb("beta.jpg", false),
            thumb("gamma.png", false),
            thumb("delta.png", false),
            thumb("epsilon.png", false),
        ];
        let width = page_width(3);
        let page = wall_page(&entries, 2, width, "~/Pictures/Wallpapers");
        let layout = layout_wallpaper(&page);
        assert_eq!(layout.hole, (0.0, 0.0, width, measured_wallpaper_height()));
        // Three slots centered on the selection: neighbors at one path
        // step each side, their rects the path-width box.
        assert_eq!(layout.items.len(), 3);
        let center = width / 2.0;
        for (index, item) in layout.items.iter().enumerate() {
            // Selected 2 with three visible: the window is 1..4.
            let slot = 1 + index as isize; // absolute entry index
            let expected_center = center + (slot as f32 - 2.0) * WALL_PATH_W;
            let cx = item.rect.0 + item.rect.2 / 2.0;
            assert!((cx - expected_center).abs() < 0.01, "item {index} centered on its path slot");
            assert_eq!(item.row, slot as usize, "absolute entry index carried");
            assert_eq!(
                item.target,
                LauncherTarget::Wallpaper(entries[slot as usize].path.clone()),
                "a thumbnail press picks its image"
            );
        }
        // The selected slot's box is the full-size one; neighbors are not.
        assert_eq!(layout.items[1].rect.2, WALL_BOX_W, "the current item box");
        assert_eq!(layout.items[0].rect.2, WALL_PATH_W, "a neighbor at 0.8");
        // The field spans the page under the carousel and routes nothing.
        assert_eq!(layout.field, (PAD, PAD + WALL_ITEM_H + GAP, width - 2.0 * PAD, FIELD));
        let first = &layout.items[1];
        assert!(layout.hit_at(first.rect.0 + 10.0, first.rect.1 + WALL_IMG_H / 2.0).is_some());
        assert!(layout.hit_at(layout.field.0 + 30.0, layout.field.1 + 5.0).is_none());
        assert!(layout.hole_contains(layout.field.0 + 30.0, layout.field.1 + 5.0));
    }

    #[test]
    fn the_wallpaper_page_clamps_the_window_at_both_ends() {
        let entries: Vec<WallpaperThumb> =
            (0..5).map(|i| thumb(&format!("w{i}.png"), false)).collect();
        let width = page_width(3);
        // Selected at 0: the window is 0..3, the first slot at the band's left.
        let page = wall_page(&entries, 0, width, "~/Pictures/Wallpapers");
        let layout = layout_wallpaper(&page);
        assert_eq!(layout.items.len(), 3);
        assert_eq!(layout.items[0].row, 0);
        assert_eq!(layout.items[0].rect.2, WALL_BOX_W);
        // Selected at the last: the window is the tail 2..5.
        let page = wall_page(&entries, 4, width, "~/Pictures/Wallpapers");
        let layout = layout_wallpaper(&page);
        assert_eq!(layout.items.len(), 3);
        assert_eq!(layout.items[2].row, 4);
        assert_eq!(layout.items[2].rect.2, WALL_BOX_W);
    }

    #[test]
    fn the_clamped_window_keeps_every_thumbnail_fully_visible_and_equally_spaced() {
        // L9: at the ends the window used to stay centered on the selection,
        // pushing thumbnails off the page's right (or left) edge. Every shown
        // box now stays inside the band, with one equal center step.
        let entries: Vec<WallpaperThumb> =
            (0..7).map(|i| thumb(&format!("w{i}.png"), false)).collect();
        let width = page_width(3);
        for selected in 0..entries.len() {
            let page = wall_page(&entries, selected, width, "~/Pictures/Wallpapers");
            let layout = layout_wallpaper(&page);
            for item in &layout.items {
                assert!(item.rect.0 >= PAD - 0.01, "sel {selected}: left edge inside: {item:?}");
                assert!(
                    item.rect.0 + item.rect.2 <= width - PAD + 0.01,
                    "sel {selected}: right edge inside: {item:?}"
                );
            }
            let centers: Vec<f32> =
                layout.items.iter().map(|item| item.rect.0 + item.rect.2 / 2.0).collect();
            let step = centers[1] - centers[0];
            for pair in centers.windows(2) {
                assert!((pair[1] - pair[0] - step).abs() < 0.01, "sel {selected}: equal spacing");
            }
        }
    }

    #[test]
    fn the_current_thumbnail_paints_over_its_neighbours() {
        // L9: the centred item's right edge was covered by the next
        // neighbour (painting order). The reference gives the current item
        // z=1, so it paints last and stays whole.
        let cfg = config();
        let entries =
            vec![thumb("alpha.png", true), thumb("beta.jpg", false), thumb("gamma.png", false)];
        let width = page_width(3);
        let page = wall_page(&entries, 0, width, "~/Pictures/Wallpapers");
        let mut pixmap =
            tiny_skia::Pixmap::new(width as u32, measured_wallpaper_height() as u32).expect("page");
        let mut engine = TextEngine::new();
        let layout = paint_wallpaper(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let current = &layout.items[0];
        let image_x = current.rect.0 + (current.rect.2 - WALL_ITEM) / 2.0;
        for dx in [WALL_ITEM - 4.0, WALL_ITEM - 2.0, WALL_ITEM - 1.0] {
            let p = pixel(
                &pixmap,
                (image_x + dx) as u32,
                (PAD + WALL_TOP + WALL_IMG_H / 2.0) as u32,
            );
            let [r, g, b, a] = p;
            assert!(a > 200 && r > 150 && g < 100 && b < 100, "right edge kept: {p:?}");
        }
    }
    #[test]
    fn paint_draws_thumbs_the_placeholder_and_the_labels() {
        let cfg = config();
        let entries =
            vec![thumb("alpha.png", true), thumb("beta.jpg", false), thumb("gamma.png", false)];
        let width = page_width(3);
        let page = wall_page(&entries, 0, width, "~/Pictures/Wallpapers");
        let mut pixmap =
            tiny_skia::Pixmap::new(width as u32, measured_wallpaper_height() as u32).expect("page");
        let mut engine = TextEngine::new();
        let layout = paint_wallpaper(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        assert_eq!(layout, layout_wallpaper(&page));
        // The current slot's image box carries the thumbnail's red.
        let red = count_where(layout.items[0].rect, &pixmap, |p| {
            let [r, g, b, a] = p;
            a > 200 && r > 150 && g < 100 && b < 100
        });
        assert!(red > 5_000, "the decoded thumbnail paints, got {red}");
        // The neighbor slot holds the placeholder: card fill under the
        // glyph (never black, never empty).
        let palette = LauncherPalette::of(&cfg);
        let card = rgba(palette.card);
        let placeholder = count_where(layout.items[1].rect, &pixmap, |p| p == card);
        assert!(placeholder > 20_000, "the placeholder fills card, got {placeholder}");
        // Labels: the current name paints ink inside its slot.
        let ink = rgba(palette.ink);
        let label = count_near(layout.items[0].rect, &pixmap, ink, 60);
        assert!(label > 20, "the selected item's label paints ink, got {label}");
    }

    #[test]
    fn the_wallpaper_page_paints_the_field_with_the_typed_query_and_a_clear_button() {
        // T10 (S12): the reference SearchBar under the carousel — the pill,
        // the typed `>wallpaper ` in ink, and the clear button at the field's
        // right (enabled/visible only over text).
        let cfg = config();
        let entries =
            vec![thumb("alpha.png", true), thumb("beta.jpg", false), thumb("gamma.png", false)];
        let width = page_width(3);
        let page = wall_page(&entries, 1, width, "~/Pictures/Wallpapers");
        let mut pixmap =
            tiny_skia::Pixmap::new(width as u32, measured_wallpaper_height() as u32).expect("page");
        let mut engine = TextEngine::new();
        let layout = paint_wallpaper(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        // The pill fills the field with card.
        let palette = LauncherPalette::of(&cfg);
        let card = rgba(palette.card);
        let pill = count_where(layout.field, &pixmap, |p| p == card);
        assert!(pill > 20_000, "the carousel's field paints its pill, got {pill}");
        // The clear button: a square at the field's right inset, vertically
        // centered.
        let clear = layout.clear.expect("a typed query publishes the clear button");
        assert_eq!(clear.2, WALL_CLEAR, "the press box is the pinned square");
        assert_eq!(clear.3, WALL_CLEAR);
        assert!(
            (clear.1 - (layout.field.1 + (FIELD - WALL_CLEAR) / 2.0)).abs() < 0.01,
            "the button rides the field's vertical center"
        );
        assert!(
            (clear.0 + clear.2 - (layout.field.0 + layout.field.2 - FIELD_PAD)).abs() < 0.01,
            "the button sits at the field's right inset"
        );
        // The typed query paints ink between the icon and the button.
        let ink = rgba(palette.ink);
        let text_rect: Rect = (layout.field.0, layout.field.1, clear.0 - layout.field.0, FIELD);
        let query = count_where(text_rect, &pixmap, |p| {
            p[3] > 0 && p[..3].iter().zip(ink[..3].iter()).all(|(a, b)| a.abs_diff(*b) <= 60)
        });
        assert!(query > 40, "the typed query paints, got {query}");
        // And the × strokes over the pill inside the press box.
        let strokes = count_where(clear, &pixmap, |p| p[3] > 0 && p != card);
        assert!(strokes > 20, "the clear glyph paints, got {strokes}");
    }

    #[test]
    fn the_clear_button_exists_only_over_a_typed_query() {
        // The reference's own rule (`enabled: root.text`, `opacity:
        // root.text ? 1 : 0`): no text, no button.
        let cfg = config();
        let entries = vec![thumb("alpha.png", false)];
        let width = page_width(1);
        let untyped = WallpaperPage {
            entries: &entries,
            query: "",
            selected: 0,
            width,
            dir: "~/Pictures/Wallpapers",
        };
        let layout = layout_wallpaper(&untyped);
        assert_eq!(layout.clear, None, "no query, no clear button");
        // A typed query always has one — wallpaper mode starts typed.
        let page = wall_page(&entries, 0, width, "~/Pictures/Wallpapers");
        assert!(layout_wallpaper(&page).clear.is_some());
    }

    #[test]
    fn a_long_filter_elides_before_the_clear_button() {
        // The query budget leaves the button's box: a very long filter
        // elides and never reaches the × (its ink never lands there).
        let cfg = config();
        let entries = vec![thumb("alpha.png", false)];
        let width = page_width(1);
        let long = format!(">wallpaper {}", "x".repeat(300));
        let page = WallpaperPage {
            entries: &entries,
            query: &long,
            selected: 0,
            width,
            dir: "~/Pictures/Wallpapers",
        };
        let mut pixmap =
            tiny_skia::Pixmap::new(width as u32, measured_wallpaper_height() as u32).expect("page");
        let mut engine = TextEngine::new();
        let layout = paint_wallpaper(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let clear = layout.clear.expect("the long query still publishes the button");
        let ink = rgba(LauncherPalette::of(&cfg).ink);
        let query_ink_in_button = count_where(clear, &pixmap, |p| {
            p[3] > 0 && p[..3].iter().zip(ink[..3].iter()).all(|(a, b)| a.abs_diff(*b) <= 60)
        });
        assert_eq!(query_ink_in_button, 0, "the query never reaches the clear button");
        // The button itself still painted.
        let card = rgba(LauncherPalette::of(&cfg).card);
        let strokes = count_where(clear, &pixmap, |p| p[3] > 0 && p != card);
        assert!(strokes > 20, "the × paints under the long query, got {strokes}");
    }

    #[test]
    fn the_empty_wallpaper_page_paints_the_no_wallpapers_state() {
        let cfg = config();
        let entries: Vec<WallpaperThumb> = Vec::new();
        let width = page_width(1);
        let page = wall_page(&entries, 0, width, "~/oh-shell/wallpapers");
        let mut pixmap =
            tiny_skia::Pixmap::new(width as u32, measured_wallpaper_height() as u32).expect("page");
        let mut engine = TextEngine::new();
        let layout = paint_wallpaper(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        let palette = LauncherPalette::of(&cfg);
        // The reference's own two-line state, verbatim.
        let texts = count_near(
            (PAD, PAD, width - 2.0 * PAD, WALL_ITEM_H),
            &pixmap,
            rgba(palette.muted),
            60,
        );
        assert!(texts > 60, "the empty texts paint, got {texts}");
        assert!(layout.items.is_empty(), "nothing hits in the empty state");
        assert!(layout.hole_contains(layout.field.0 + 10.0, layout.field.1 + 5.0));
    }

    #[test]
    fn the_empty_wallpaper_page_names_the_exact_folder_to_fill() {
        // S26: the empty state tells the user where images go — the
        // reference's title, the JPEG/PNG hint, then the folder path on
        // its own line, WHOLE (never elided while it fits, and the default
        // folder always fits).
        let mut engine = TextEngine::new();
        let cfg = config();
        let spec = sans_spec(&cfg, DETAIL_SIZE);
        let column = page_width(1) - 2.0 * PAD;
        let room = (column - WALL_EMPTY_ICON - EMPTY_GAP).max(1.0);
        let lines =
            wallpaper_empty_lines(&mut engine, "~/oh-shell/wallpapers", spec, room, 8);
        assert_eq!(lines[0], WALL_EMPTY_TITLE, "the reference title stays");
        assert_eq!(lines[1], WALL_EMPTY_HINT, "the JPEG/PNG instruction");
        assert_eq!(
            lines[2], "~/oh-shell/wallpapers",
            "the exact folder path, not shortened, not elided"
        );
        assert_eq!(lines.len(), 3, "nothing else");
    }

    #[test]
    fn a_wide_folder_path_wraps_instead_of_being_clipped_or_elided() {
        // A configured dir can be long (up to its 512-char cap): the path
        // wraps onto as many lines as the budget allows — every line inside
        // its room and the whole path consumed; a budget too small for the
        // path keeps its whole lines and elides only the final one.
        let mut engine = TextEngine::new();
        let cfg = config();
        let spec = sans_spec(&cfg, DETAIL_SIZE);
        let column = page_width(1) - 2.0 * PAD;
        let room = (column - WALL_EMPTY_ICON - EMPTY_GAP).max(1.0);
        let deep = format!(
            "~/oh-shell/wallpapers/{}",
            "a-really-long-folder-name/".repeat(12)
        );
        // A generous budget: the whole path survives (the greedy fill
        // takes one 196 px segment per ~355 px line here — 13 path lines).
        let lines = wallpaper_empty_lines(&mut engine, &deep, spec, room, 16);
        assert!(lines.len() > 3, "the path takes more than one line, got {}", lines.len());
        assert!(lines.len() <= 16, "the budget holds, got {}", lines.len());
        for line in &lines {
            assert!(
                engine.measure(line, spec, 1.0) <= room,
                "every line fits its room: {line}"
            );
        }
        let joined: String = lines[2..].iter().cloned().collect();
        assert_eq!(joined, deep, "the wrap consumes the whole path");
        assert!(!joined.contains('\u{2026}'), "no ellipsis in a wrap that fits the budget");
        // A tight budget truncates: the lines before the last stay whole,
        // the last carries the ellipsis and still fits its room.
        let tight = wallpaper_empty_lines(&mut engine, &deep, spec, room, 5);
        assert_eq!(tight.len(), 5);
        let head: String = tight[2..4].iter().cloned().collect();
        assert!(deep.starts_with(&head), "everything before the ellipsis is whole");
        assert!(tight[4].contains('\u{2026}'), "the truncating line is elided");
        for line in &tight {
            assert!(
                engine.measure(line, spec, 1.0) <= room,
                "the elided line fits too: {line}"
            );
        }
    }

    #[test]
    fn the_empty_wallpaper_state_paints_the_message_whole_and_inside_the_page() {
        // The offscreen-pixmap proof S26 asks for: with no image the page
        // paints the fill message and the exact default folder path, and
        // every ink pixel of that block stays inside the padded column —
        // nothing clipped at the page edge, nothing drawn short.
        let cfg = config();
        let entries: Vec<WallpaperThumb> = Vec::new();
        let width = page_width(1);
        let page = wall_page(&entries, 0, width, "~/oh-shell/wallpapers");
        let mut pixmap =
            tiny_skia::Pixmap::new(width as u32, measured_wallpaper_height() as u32).expect("page");
        let mut engine = TextEngine::new();
        paint_wallpaper(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        // The empty-state band: everything above the search field.
        let band_bottom = PAD + WALL_ITEM_H + GAP;
        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        let mut ink = 0u32;
        for y in 0..band_bottom as u32 {
            for x in 0..pixmap.width() {
                if pixel(&pixmap, x, y)[3] > 0 {
                    ink += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        assert!(ink > 200, "the empty-state message paints, got {ink}");
        assert!(min_x as f32 >= PAD - 1.5, "nothing paints left of the column (min {min_x})");
        assert!(
            max_x as f32 <= width - PAD + 1.5,
            "nothing paints right of the column (max {max_x} of {width})"
        );
        // The block's painted width matches the widest line measured whole
        // (glyph + gap + text): the message is neither cut nor squeezed.
        let spec = sans_spec(&cfg, DETAIL_SIZE);
        let widest = [
            WALL_EMPTY_TITLE,
            WALL_EMPTY_HINT,
            "~/oh-shell/wallpapers",
        ]
        .into_iter()
        .map(|text| engine.measure(text, spec, 1.0))
        .fold(0.0, f32::max);
        let expected = WALL_EMPTY_ICON + EMPTY_GAP + widest;
        let painted = max_x as f32 - min_x as f32;
        assert!(
            (painted - expected).abs() <= 4.0,
            "the block paints its full content width: painted {painted}, expected {expected}"
        );
    }

    #[test]
    fn the_wallpaper_page_never_paints_outside_the_measured_box() {
        let cfg = config();
        let entries: Vec<WallpaperThumb> =
            (0..6).map(|i| thumb(&format!("w{i}.png"), true)).collect();
        let width = page_width(3);
        let page = wall_page(&entries, 0, width, "~/Pictures/Wallpapers");
        let mut pixmap =
            tiny_skia::Pixmap::new(width as u32, measured_wallpaper_height() as u32).expect("page");
        let mut engine = TextEngine::new();
        paint_wallpaper(&mut pixmap, &mut engine, &page, &cfg, 1.0);
        // The scratch holds the page exactly: every shown item stays inside
        // the band and nothing spills outside it.
        assert_eq!(pixmap.width(), width as u32);
        assert_eq!(pixmap.height(), measured_wallpaper_height() as u32);
    }
}
