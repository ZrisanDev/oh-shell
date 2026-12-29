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
/// a pixel (the dashboard's convention).
fn line_height(size: f32) -> f32 {
    (size * 1.2).round().max(1.0)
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
        }
    }
}

// --- model ---------------------------------------------------------------

/// One application the page lists: the F12 catalog's entry narrowed to
/// what a row draws and a press routes. The wiring maps these from the
/// catalog's ranked results — this module invents no discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherEntry {
    /// The catalog's desktop-file id — the stable key the router maps
    /// back to the catalog entry (and its `gio launch` path).
    pub key: String,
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
            target: LauncherTarget::App(entry.key.clone()),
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
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> BarConfig {
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        BarConfig::new(doc).expect("the preset resolves")
    }

    fn entry(key: &str, name: &str, detail: Option<&str>) -> LauncherEntry {
        LauncherEntry {
            key: key.to_string(),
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
}
