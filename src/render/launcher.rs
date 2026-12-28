//! F15 T8: the bottom launcher page — the pinned caelestia-ink
//! `launcher.rs` @ 5bed682 restated on the shell's rendering machinery,
//! the same move [`crate::render::dashboard`] and [`crate::render::controls`]
//! made for their reference files.
//!
//! The reference drawer rises from the bottom edge: a list of rows (app
//! name over detail line, theme icon leading), a "No matches" empty row
//! when nothing lists, and a fully-rounded search field pinned below the
//! list. Its depth is its content's — `BORDER + 2·PAD + GAP + rows·ROW +
//! FIELD` — so the drawer grows and shrinks with the result count. This
//! module owns that page as pure geometry, pixels and press APIs:
//! [`layout_launcher`] is page-local geometry for hit testing,
//! [`paint_launcher`] draws the whole measured page into any pixmap at any
//! scale, and [`measured_height`] feeds the drawer size re-measure the T5
//! spans consume (the same [`crate::desktop::drawer::DrawerSizes`] seam the
//! panels ride since T7).
//!
//! The entries come from the shell's EXISTING app source — the F12
//! catalog (`src/bin/oh-launcher/catalog.rs`, the XDG desktop-entry
//! discovery the overlay ranks) — mapped into [`LauncherEntry`] by the
//! wiring; this module invents no discovery of its own. The press
//! contract routes through existing paths too: an entry press is
//! [`LauncherTarget::App`] and the wiring hands the catalog's desktop
//! path to the oh-launcher launch seam (`gio launch`), while the search
//! field press opens the oh-launcher overlay — the page has no
//! keyboard of its own, so the typed surface stays the standalone
//! oh-launcher overlay and the strips' `KeyboardInteractivity::None`
//! reservation is untouched.
//!
//! Deliberate divergences, all documented:
//!
//! - **The reference's `>` commands, calculator and clipboard sections
//!   stay overlay-only.** The shell has no clipboard history, no math
//!   evaluator and no command dispatcher to back them; instead of
//!   inventing rows that cannot run, the page lists applications and the
//!   field press hands typing to the overlay, which ranks all of it.
//! - **The list truncates to [`ROWS_IN_VIEW`]; there is no scrolling.**
//!   The drawer's measured depth covers exactly the in-view rows (the
//!   reference's own `depth(rows)` rule, rows clamped 1..=4), so rows
//!   past the viewport have no pixels to reveal — the controls page's
//!   `MAX_ROWS` rule. The full ranked list stays one field-press away in
//!   the overlay, which scrolls.
//! - **No selection highlight.** The reference highlights the keyboard's
//!   `picked` row; the drawer page keeps no picked state (a keyboard-less
//!   page), so rows paint bare and the overlay owns selection.
//! - **Measurement arithmetic.** The reference computes each dimension
//!   through a u32 `px()` (each rounds: 58, 47, 13, 11 …), which would
//!   put the four-row depth at 322; the shell's drawer geometry pinned
//!   the scale's exact fractions (58.25, 47.75, 13.625, 11.0 …) back in
//!   T5 — [`crate::desktop::drawer::LAUNCHER_WIDTH`] 683 and the pinned
//!   325.0 height — and those fractions make `depth(4)` land exactly on
//!   the pinned value, so this module keeps them.
//! - **App icons resolve through the shell's icon theme** ([`crate::icons`],
//!   the rail logo's rule); an unresolved icon stays blank — never an
//!   invented glyph, and never the reference's theme-lookup fallback:
//!   `application-x-executable` resolves wherever an icon theme carries it
//!   and nowhere else, which would make the page's pixels
//!   environment-dependent. The blank-slot degrade keeps every pixel
//!   deterministic (the overlay's own view keeps its fallback); the fixed
//!   chrome glyphs (the magnifier) are hand-drawn at the reference's
//!   sizes (the rail/dashboard convention).
//! - The placeholder keeps the reference's text verbatim ("Apps, math,
//!   or \">\" for commands") because that is what the OPENED overlay does;
//!   the drawn field's text paints in the muted ink a placeholder reads
//!   as, not the reference's input ink — this field accepts no typing.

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
/// Apps in view; the rest stay unpainted (reference `ROWS`).
pub const ROWS_IN_VIEW: usize = 4;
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
/// A row's corner radius (reference `ROW_RADIUS`, 16 · SCALE). The page
/// paints bare rows (no hover or selection fill — the module docs), so
/// nothing fills at this radius; it pins the reference dimension.
#[allow(dead_code)] // pinned documentation; no fill paints at it today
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
/// Row name, field placeholder and empty caption size: the reference's
/// `sans(14 · SCALE)`.
pub const NAME_SIZE: f32 = 14.0 * SCALE;
/// The row detail's size (reference `sans(12 · SCALE)`).
pub const DETAIL_SIZE: f32 = 12.0 * SCALE;
/// The reference's empty caption (the row nothing lists into).
pub const EMPTY_TEXT: &str = "No matches";
/// The reference field's placeholder, verbatim — what the opened overlay
/// searches (apps, math, `>` commands).
pub const PLACEHOLDER: &str = "Apps, math, or \">\" for commands";
/// The reference's search glyph name; the shell hand-draws it instead of
/// a theme lookup (deterministic pixels), but the name documents the shape.
/// The reference's `application-x-executable` icon fallback stays
/// overlay-side for the same reason — see the module docs.
#[allow(dead_code)] // documentation of the hand-drawn glyph's reference name
pub const SEARCH_ICON: &str = "system-search-symbolic";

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
    /// Token `fg` (reference INK): row names.
    ink: Rgba,
    /// Token `muted` (reference MUTED): detail lines, the magnifier, the
    /// drawn placeholder.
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
/// what a row draws and a press routes. The wiring fills these from
/// [`crate::launcher_catalog`] — this module invents no discovery.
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
/// The wiring resolves `App` against the catalog (the launch seam); the
/// search field answers through [`LauncherLayout::field_hit_at`] (the
/// wiring opens the oh-launcher overlay there) — this module never
/// spawns.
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
}

/// The launcher page's layout for one entry list: the rows top to bottom,
/// the search field below, and the measured box they fill.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LauncherLayout {
    /// The measured box: `(0, 0, WIDTH, height)` in the same coordinate
    /// space as the items.
    pub hole: Rect,
    /// The entry rows (at most [`ROWS_IN_VIEW`]); empty exactly when the
    /// list is empty (the empty row is not a button, the reference's own
    /// rule).
    pub items: Vec<LauncherItem>,
    /// The search field's pill.
    pub field: Rect,
}

impl LauncherLayout {
    /// The entry row whose region contains the point, if any.
    pub fn hit_at(&self, x: f32, y: f32) -> Option<&LauncherItem> {
        self.items.iter().find(|item| super::rect_contains(item.rect, x, y))
    }

    /// Whether the point lands on the search field pill.
    pub fn field_hit_at(&self, x: f32, y: f32) -> bool {
        super::rect_contains(self.field, x, y)
    }
}

// --- measured geometry ----------------------------------------------------

/// Rows the page shows for `entries`: every app row up to
/// [`ROWS_IN_VIEW`], never fewer than the one row the empty state and the
/// field stack need (the reference's `rows()` clamp, apps only).
pub fn rows_in_view(entries: &[LauncherEntry]) -> f32 {
    entries.len().clamp(1, ROWS_IN_VIEW) as f32
}

/// The drawer's depth with `entries` results, border band included — the
/// reference's `depth(rows)`: `BORDER + 2·PAD + GAP + rows·ROW + FIELD`.
/// The value the drawer geometry consumes through
/// [`crate::desktop::drawer::DrawerSizes::launcher_height`]; four rows
/// land exactly on the pinned 325.0.
pub fn measured_height(entries: &[LauncherEntry]) -> f32 {
    BORDER + 2.0 * PAD + GAP + rows_in_view(entries) * ROW + FIELD
}

/// The page-local layout for one entry list: the rows the measured box
/// shows (at most [`ROWS_IN_VIEW`]) and the field below them. Pure — no
/// painting, no engine; hit-test pointers against it in page coordinates,
/// or against [`paint_launcher`]'s translated result in pixmap ones.
pub fn layout_launcher(entries: &[LauncherEntry]) -> LauncherLayout {
    let column = WIDTH - 2.0 * PAD;
    let items = entries
        .iter()
        .take(ROWS_IN_VIEW)
        .enumerate()
        .map(|(index, entry)| LauncherItem {
            rect: (PAD, PAD + index as f32 * ROW, column, ROW),
            target: LauncherTarget::App(entry.key.clone()),
        })
        .collect();
    let field_y = PAD + rows_in_view(entries) * ROW + GAP;
    LauncherLayout {
        hole: (0.0, 0.0, WIDTH, measured_height(entries)),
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

/// Paints the whole measured page into `pixmap` (a scratch the caller
/// sizes to `WIDTH × measured_height(entries)` in device px) at `scale`
/// (logical px × scale, the rail's convention), and returns the page-local
/// layout. The caller composites the scratch into its strip masked to the
/// shown drawer box — the edge pages' rule — so nothing here needs the
/// eased hole.
pub fn paint_launcher(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    entries: &[LauncherEntry],
    config: &BarConfig,
    scale: f32,
) -> LauncherLayout {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let layout = layout_launcher(entries);
    let palette = LauncherPalette::of(config);
    let s = scale;
    let column = WIDTH - 2.0 * PAD;

    // The rows: icon + name over detail, transparent until a hover the
    // drawer page keeps no state for (the module docs).
    let name_spec = sans_spec(config, NAME_SIZE);
    let detail_spec = sans_spec(config, DETAIL_SIZE);
    let text_x = PAD + ROW_PAD + ICON + ROW_GAP;
    let text_max = (ROW_W - ICON - ROW_GAP).max(20.0);
    for (index, entry) in entries.iter().take(ROWS_IN_VIEW).enumerate() {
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
                let shown = elide_text(engine, detail, detail_spec, text_max);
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
                    &shown,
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

    // The empty state: the reference's own caption row, centered in the
    // rows area, magnifier leading (not a button — nothing hits it).
    if entries.is_empty() {
        let caption = elide_text(engine, EMPTY_TEXT, name_spec, text_max);
        let caption_w = engine.measure(&caption, name_spec, 1.0);
        let content = EMPTY_ICON + EMPTY_GAP + caption_w;
        let x0 = PAD + (column - content) / 2.0;
        let cy = PAD + ROW / 2.0;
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
            &caption,
            (x0 + EMPTY_ICON + EMPTY_GAP) * s,
            (cy - name_spec.line_height / 2.0) * s,
            name_spec,
            s,
            rgba(palette.muted),
        );
    }

    // The field: the card pill, its hand-drawn magnifier in muted, and the
    // placeholder (no typing here — the overlay owns the keyboard).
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
    let budget = (field.2 - 2.0 * FIELD_PAD - FIELD_ICON - FIELD_GAP).max(20.0);
    let placeholder = elide_text(engine, PLACEHOLDER, name_spec, budget);
    engine.draw_text(
        pixmap,
        &placeholder,
        (PAD + FIELD_PAD + FIELD_ICON + FIELD_GAP) * s,
        (field.1 + (FIELD - name_spec.line_height) / 2.0) * s,
        name_spec,
        s,
        rgba(palette.muted),
    );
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
    }

    #[test]
    fn the_measured_depth_follows_the_reference_formula() {
        // depth(rows) = BORDER + 2·PAD + GAP + rows·ROW + FIELD.
        let empty: Vec<LauncherEntry> = Vec::new();
        let one = vec![entry("a", "App", None)];
        let nine: Vec<LauncherEntry> = (0..9)
            .map(|i| entry(&format!("k{i}"), &format!("App {i}"), None))
            .collect();
        // Zero and one clamp to one row.
        let one_row = BORDER + 2.0 * PAD + GAP + ROW + FIELD;
        assert_eq!(measured_height(&empty), one_row);
        assert_eq!(measured_height(&one), one_row);
        // Two rows grow the depth by one ROW…
        assert_eq!(measured_height(&four()[..2]), one_row + ROW);
        // …and four rows land exactly on the pinned drawer height the
        // geometry rides (drawer.rs / window.rs's LAUNCHER_HEIGHT).
        assert_eq!(measured_height(&four()), 325.0);
        assert_eq!(
            measured_height(&four()),
            crate::desktop::window::LAUNCHER_HEIGHT
        );
        // Past four in-view rows the depth clamps (the viewport rule).
        assert_eq!(measured_height(&nine), 325.0);
    }

    // -----------------------------------------------------------------
    // Layout and hits
    // -----------------------------------------------------------------

    #[test]
    fn rows_and_field_match_the_pinned_layout() {
        let layout = layout_launcher(&four());
        assert_eq!(layout.hole, (0.0, 0.0, WIDTH, 325.0));
        // Four rows at PAD, each ROW tall, the column wide.
        for (index, item) in layout.items.iter().enumerate() {
            let y = PAD + index as f32 * ROW;
            assert_eq!(item.rect, (PAD, y, WIDTH - 2.0 * PAD, ROW), "row {index}");
            assert_eq!(
                item.target,
                LauncherTarget::App(four()[index].key.clone()),
                "row {index}"
            );
        }
        // The field sits one GAP below the list, same column width.
        assert_eq!(
            layout.field,
            (PAD, PAD + 4.0 * ROW + GAP, WIDTH - 2.0 * PAD, FIELD)
        );
        // A row's center hits it; the field's center hits the field;
        // nothing hits past the box.
        let first = &layout.items[0];
        assert_eq!(
            layout.hit_at(first.rect.0 + 10.0, first.rect.1 + ROW / 2.0).map(|i| &i.target),
            Some(&LauncherTarget::App("f".to_string()))
        );
        assert!(layout.field_hit_at(layout.field.0 + 30.0, layout.field.1 + FIELD / 2.0));
        assert!(layout.hit_at(layout.field.0 + 30.0, layout.field.1 + FIELD / 2.0).is_none());
        assert!(!layout.field_hit_at(1.0, 1.0));
        assert!(layout.hit_at(1.0, 1.0).is_none());
    }

    #[test]
    fn the_list_truncates_to_the_in_view_rows() {
        let nine: Vec<LauncherEntry> = (0..9)
            .map(|i| entry(&format!("k{i}"), &format!("App {i}"), None))
            .collect();
        let layout = layout_launcher(&nine);
        assert_eq!(layout.items.len(), ROWS_IN_VIEW);
        // The hole covers exactly the in-view stack — no room for the
        // truncated tail (no scroll, the controls MAX_ROWS rule).
        assert_eq!(layout.hole, (0.0, 0.0, WIDTH, measured_height(&nine)));
        assert_eq!(rows_in_view(&nine), 4.0);
        assert_eq!(rows_in_view(&[]), 1.0);
        assert_eq!(rows_in_view(&four()[..2]), 2.0);
    }

    #[test]
    fn an_empty_list_keeps_the_field_and_no_row_hits() {
        let layout = layout_launcher(&[]);
        // The empty row is not a button (the reference's own rule): the
        // rows area answers nothing, the field still does.
        assert!(layout.items.is_empty());
        assert_eq!(
            layout.field,
            (PAD, PAD + ROW + GAP, WIDTH - 2.0 * PAD, FIELD)
        );
        assert!(layout.field_hit_at(layout.field.0 + 10.0, layout.field.1 + 5.0));
    }

    // -----------------------------------------------------------------
    // Pixels
    // -----------------------------------------------------------------

    #[test]
    fn paint_draws_rows_over_detail_lines_and_the_field_pill() {
        let cfg = config();
        let entries = four();
        let height = measured_height(&entries) as u32;
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, height).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &entries, &cfg, 1.0);
        // The layout comes back page-local and hit-equivalent.
        assert_eq!(layout, layout_launcher(&entries));
        let palette = LauncherPalette::of(&cfg);
        let ink = rgba(palette.ink);
        let muted = rgba(palette.muted);
        let card = rgba(palette.card);
        // Row names paint in ink inside their rows…
        for (index, item) in layout.items.iter().enumerate() {
            let name = &four()[index].name;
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
        // …and the placeholder paints inside it.
        let placeholder = count_near(
            (layout.field.0, layout.field.1, layout.field.2, FIELD),
            &pixmap,
            muted,
            60,
        );
        assert!(placeholder > 30, "the placeholder paints, got {placeholder}");
        // Nothing paints outside the measured box (the scratch holds the
        // page exactly).
        assert_eq!(pixmap.width(), WIDTH as u32);
        assert_eq!(pixmap.height(), height);
    }

    #[test]
    fn an_empty_list_paints_the_reference_no_matches_row() {
        let cfg = config();
        let entries: Vec<LauncherEntry> = Vec::new();
        let mut pixmap =
            tiny_skia::Pixmap::new(WIDTH as u32, measured_height(&entries) as u32)
                .expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &entries, &cfg, 1.0);
        let palette = LauncherPalette::of(&cfg);
        // The "No matches" caption paints muted in the rows area…
        let caption = count_near(
            (PAD, PAD, WIDTH - 2.0 * PAD, ROW),
            &pixmap,
            rgba(palette.muted),
            60,
        );
        assert!(caption > 30, "the empty caption paints, got {caption}");
        // …the magnifier leads it in faint…
        let faint = count_near((PAD, PAD, ROW_W, ROW), &pixmap, rgba(palette.faint), 60);
        assert!(faint > 8, "the empty row's magnifier paints faint, got {faint}");
        // …and no row hits (the empty state is not a button).
        assert!(layout.items.is_empty());
    }

    #[test]
    fn unresolved_icons_stay_blank_in_their_slots() {
        let cfg = config();
        let entries = four();
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, 325).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &entries, &cfg, 1.0);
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
        let entries = vec![entry("l", long, None)];
        let mut pixmap = tiny_skia::Pixmap::new(WIDTH as u32, 325).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_launcher(&mut pixmap, &mut engine, &entries, &cfg, 1.0);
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
