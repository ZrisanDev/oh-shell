//! oh-launcher themed search view (F12 T3, S1–S2).
//!
//! Pure rendering layer for the launcher: state (query, caret, keyboard
//! selection, scroll, launch error), geometry, and a tiny-skia paint themed
//! like the bar. Input events and the on-demand Wayland window are F12 T4;
//! launching is F12 T2 and only needs [`LauncherView::selected_entry`].
//!
//! Module wiring, pinned by `tests/launcher_view.rs` and planned for T4's
//! `src/bin/oh-launcher/main.rs` — both declare at their crate root:
//!
//! ```ignore
//! #[path = "catalog.rs"] mod catalog;
//! #[path = "view.rs"] mod view;
//! ```
//!
//! so `crate::catalog` resolves identically in the binary and the test
//! harness. `view/text.rs` and `view/icons.rs` reuse the bar's raster and
//! icon modules verbatim through `#[path]`; the bar itself is untouched.
//!
//! Geometry is computed in logical pixels; `scale` (set once per output,
//! fractional-scale friendly) multiplies into device pixels at paint time.
//! All colors are straight-alpha RGBA; fills use opaque blends so painted
//! pixels stay assertable.

#[path = "view/icons.rs"]
pub mod icons;
#[path = "view/text.rs"]
pub mod text;

use crate::catalog::{AppEntry, Catalog};
use tiny_skia::{Paint, Pixmap, PixmapPaint, Transform};

/// Straight-alpha RGBA color.
pub type Rgba = [u8; 4];

// Logical geometry constants (device pixels = logical * scale).
const PAD_X: f32 = 14.0;
const QUERY_TOP: f32 = 10.0;
const QUERY_H: f32 = 24.0;
const SEP_GAP: f32 = 6.0;
const LIST_GAP: f32 = 6.0;
const ROW_H_DEFAULT: f32 = 36.0;
const ROW_X: f32 = 6.0;
const ROW_RADIUS: f32 = 8.0;
const ICON_X: f32 = 9.0;
const ICON_Y: f32 = 6.0;
const NAME_GAP: f32 = 11.0;
const NAME_LINE_GAP: f32 = 12.0;
const BANNER_H: f32 = 26.0;
const CARET_W: f32 = 2.0;
const DEFAULT_HEIGHT: f32 = 480.0;

/// Theme tokens for the launcher surface; the defaults reproduce the bar's
/// built-in Tokyo Night look (dim/separator are pre-blended opaque colors so
/// glyph coverage blending stays exact).
#[derive(Clone, Debug)]
pub struct ViewStyle {
    pub bg: Rgba,
    pub fg: Rgba,
    pub accent: Rgba,
    pub hover: Rgba,
    /// Pre-blended secondary text color (opaque).
    pub dim: Rgba,
    /// Launch-error color (opaque); the banner mixes it over `bg`.
    pub urgent: Rgba,
    pub family: String,
    pub name_size: f32,
    pub query_size: f32,
    pub small_size: f32,
    pub icon_size: f32,
    pub row_height: f32,
}

impl Default for ViewStyle {
    fn default() -> Self {
        Self {
            bg: [0x1a, 0x1b, 0x26, 0xff],
            fg: [0xc0, 0xca, 0xf5, 0xff],
            accent: [0x7a, 0xa2, 0xf7, 0xff],
            hover: [0x2f, 0x33, 0x4d, 0xff],
            dim: [0x8b, 0x93, 0xae, 0xff],
            urgent: [0xf7, 0x76, 0x8e, 0xff],
            family: "Noto Sans".to_string(),
            name_size: 14.0,
            query_size: 15.0,
            small_size: 12.0,
            icon_size: 24.0,
            row_height: ROW_H_DEFAULT,
        }
    }
}

impl ViewStyle {
    /// Line height paired with each font size (`size * 1.3` rounded).
    fn line_of(&self, size: f32) -> f32 {
        (size * 1.3).round()
    }

    /// Font spec for a text run.
    fn spec(&self, size: f32) -> text::TextSpec<'_> {
        text::TextSpec {
            size,
            line_height: self.line_of(size),
            family: &self.family,
        }
    }
}

/// What the list area communicates when it cannot show results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Results are listed.
    Ready,
    /// The catalog itself has no visible applications.
    NoApplications,
    /// The catalog has applications but the query matched none.
    NoResults,
}

/// One laid-out row, everything paint needs already resolved (elided text,
/// positions, tile fallback character).
#[derive(Clone, Debug)]
pub struct RowGeom {
    pub index: usize,
    pub y: f32,
    pub height: f32,
    pub selected: bool,
    pub icon_rect: [f32; 4],
    /// Icon value resolved? `false` → paint the `tile_char` tile.
    pub icon_found: bool,
    pub tile_char: char,
    pub name: String,
    pub name_x: f32,
    pub name_w: f32,
    pub generic: Option<String>,
}

/// Geometry for one surface size, in logical pixels. [`LauncherView::compute_layout`]
/// recomputes it, so it always matches the state that produced it.
#[derive(Clone, Debug)]
pub struct Layout {
    pub width: f32,
    pub height: f32,
    pub query: String,
    /// Caret bar's left edge in logical pixels: the device-shaped prefix
    /// advance converted to logical once, then the logical left padding.
    pub caret_x: f32,
    pub caret_y: f32,
    pub caret_h: f32,
    pub caret_visible: bool,
    pub rows: Vec<RowGeom>,
    /// First visible result row (scroll offset).
    pub first_visible: usize,
    /// Fully visible result rows.
    pub visible_rows: usize,
    pub list_area: [f32; 4],
    pub status: Status,
    pub status_text: String,
    /// Bottom launch-error banner: elided message and its rect.
    pub error_text: Option<String>,
    pub error_rect: [f32; 4],
}

/// Launcher view state plus its text and icon engines.
pub struct LauncherView {
    style: ViewStyle,
    scale: f32,
    catalog: Catalog,
    query: String,
    /// Byte index into `query`, always on a char boundary.
    caret: usize,
    /// Matched entries as indices into `catalog.entries` (same order
    /// `Catalog::search` would return): refresh re-scores instead of
    /// deep-cloning every matched entry on each keystroke.
    results: Vec<usize>,
    selected: usize,
    scroll: usize,
    error: Option<String>,
    caret_visible: bool,
    viewport_rows: usize,
    layout: Option<Layout>,
    engine: text::TextEngine,
    icons: icons::IconCache,
}

impl LauncherView {
    /// A view over an empty catalog with the default Tokyo Night style.
    pub fn new(scale: f32) -> LauncherView {
        Self::new_with(ViewStyle::default(), scale, icons::IconCache::from_env())
    }

    /// Explicit style and icon sources; tests pin icon resolution to fixture
    /// roots instead of touching the process environment.
    pub fn new_with(style: ViewStyle, scale: f32, icons: icons::IconCache) -> LauncherView {
        Self {
            style,
            scale,
            catalog: Catalog {
                entries: Vec::new(),
            },
            query: String::new(),
            caret: 0,
            results: Vec::new(),
            selected: 0,
            scroll: 0,
            error: None,
            caret_visible: true,
            viewport_rows: ((DEFAULT_HEIGHT - 47.0) / ROW_H_DEFAULT).floor() as usize,
            layout: None,
            engine: text::TextEngine::new(),
            icons,
        }
    }

    // -- State ------------------------------------------------------------

    /// Replaces the catalog and re-runs the current query over it.
    pub fn set_catalog(&mut self, catalog: Catalog) {
        self.catalog = catalog;
        self.refresh_results();
    }

    /// Sets the query (caret to the end) and re-runs the search.
    pub fn set_query(&mut self, query: &str) {
        self.query = query.to_string();
        self.caret = self.query.len();
        self.refresh_results();
    }

    /// Moves the caret to a byte offset, floored to the nearest char
    /// boundary so the rendered prefix never splits a grapheme.
    pub fn set_caret(&mut self, byte: usize) {
        let mut boundary = byte.min(self.query.len());
        while boundary > 0 && !self.query.is_char_boundary(boundary) {
            boundary -= 1;
        }
        self.caret = boundary;
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn set_caret_visible(&mut self, visible: bool) {
        self.caret_visible = visible;
    }

    /// Sets the output scale the next paint is rendered at.
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// Moves the keyboard selection by `delta` rows, clamped to both ends;
    /// the scroll follows so the selection stays visible.
    pub fn move_selection(&mut self, delta: isize) {
        if self.results.is_empty() {
            return;
        }
        self.selected =
            (self.selected as isize + delta).clamp(0, self.results.len() as isize - 1) as usize;
        self.ensure_selection_visible();
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    /// First visible row at the last layout (0 before any layout).
    pub fn scroll_offset(&self) -> usize {
        self.scroll
    }

    pub fn results_len(&self) -> usize {
        self.results.len()
    }

    /// The entry a launch would target right now (F12 T2/T4 glue).
    pub fn selected_entry(&self) -> Option<&AppEntry> {
        self.results
            .get(self.selected)
            .map(|&index| &self.catalog.entries[index])
    }

    /// Shows the transient launch-error banner (F12 T2 reports here).
    pub fn set_error(&mut self, message: String) {
        self.error = Some(message);
    }

    pub fn clear_error(&mut self) {
        self.error = None;
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Re-runs `Catalog::search` for the current query; selection and scroll
    /// clamp to whatever survives. The index buffer is reused across
    /// queries so keystrokes stop growing allocations after warm-up.
    fn refresh_results(&mut self) {
        let mut results = std::mem::take(&mut self.results);
        self.catalog.search_indices_into(&self.query, &mut results);
        self.results = results;
        self.selected = self.selected.min(self.results.len().saturating_sub(1));
        self.scroll = self.scroll.min(self.results.len().saturating_sub(1));
        self.ensure_selection_visible();
    }

    /// Scrolls the window so the selected row is fully visible.
    fn ensure_selection_visible(&mut self) {
        self.scroll = self.scroll.min(self.selected);
        if self.selected >= self.scroll + self.viewport_rows {
            self.scroll = (self.selected + 1).saturating_sub(self.viewport_rows);
        }
    }

    // -- Layout / paint ---------------------------------------------------

    /// Geometry for a `width x height` logical-pixel surface, also retained
    /// for the next [`paint`](Self::paint).
    pub fn compute_layout(&mut self, width: f32, height: f32) -> &Layout {
        let row_height = self.style.row_height;
        let list_top = QUERY_TOP + QUERY_H + SEP_GAP + 1.0 + LIST_GAP;
        let banner_h = if self.error.is_some() { BANNER_H } else { 0.0 };
        let list_h = (height - list_top - banner_h).max(0.0);

        // Scroll window: selection fully visible, clamped to the results.
        self.viewport_rows = ((list_h / row_height).floor() as usize).max(1);
        self.ensure_selection_visible();
        self.scroll = self
            .scroll
            .min(self.results.len().saturating_sub(self.viewport_rows));

        let style = &self.style;

        let name_x = ROW_X + ICON_X + style.icon_size + NAME_GAP;
        let avail = (width - name_x - PAD_X).max(0.0);
        let name_spec = style.spec(style.name_size);
        let generic_spec = style.spec(style.small_size);
        let icon_device = (style.icon_size * self.scale).round() as u32;

        // Rows that at least partially intersect the list area.
        let start = self.scroll;
        let count = ((list_h / style.row_height).ceil() as usize).max(1);
        let end = (start + count).min(self.results.len());

        let mut rows = Vec::with_capacity(end - start);
        for index in start..end {
            let entry = &self.catalog.entries[self.results[index]];
            let y = list_top + (index - start) as f32 * style.row_height;
            // Generic name first: capped at 40% of the text area, then the
            // name takes the rest; both elide independently.
            let mut generic = None;
            let mut generic_w = 0.0;
            if let Some(text) = entry.generic.as_deref().filter(|g| !g.trim().is_empty()) {
                let cap = avail * 0.4;
                if cap > 0.0 {
                    let (elided, w) = self.engine.elide(text, cap, generic_spec, self.scale);
                    generic = Some(elided);
                    generic_w = w;
                }
            }
            let name_max = (avail - generic_w - NAME_LINE_GAP).max(0.0);
            let (name, name_w) = self
                .engine
                .elide(&entry.name, name_max, name_spec, self.scale);
            let tile_char = entry
                .name
                .chars()
                .find(|c| !c.is_whitespace())
                .map(|c| c.to_uppercase().next().unwrap_or(c))
                .unwrap_or('?');
            let icon_found = self.icons.get(&entry.icon, icon_device).is_some();
            rows.push(RowGeom {
                index,
                y,
                height: style.row_height,
                selected: index == self.selected,
                icon_rect: [ROW_X + ICON_X, y + ICON_Y, style.icon_size, style.icon_size],
                icon_found,
                tile_char,
                name,
                name_x,
                name_w,
                generic,
            });
        }

        let (status, status_text) = if self.results.is_empty() {
            if self.catalog.entries.is_empty() {
                (
                    Status::NoApplications,
                    "No applications installed".to_string(),
                )
            } else {
                (Status::NoResults, "No matches".to_string())
            }
        } else {
            (Status::Ready, String::new())
        };

        let error_text = self.error.as_deref().map(|message| {
            let max_w = (width - 2.0 * PAD_X - 8.0).max(0.0);
            self.engine
                .elide(message, max_w, style.spec(style.small_size), self.scale)
                .0
        });

        let query_line = style.line_of(style.query_size);
        let query_top = QUERY_TOP + (QUERY_H - query_line) / 2.0;
        self.layout = Some(Layout {
            width,
            height,
            query: self.query.clone(),
            caret_x: PAD_X
                + self.engine.caret_x(
                    &self.query,
                    self.caret,
                    style.spec(style.query_size),
                    self.scale,
                ) / self.scale,
            caret_y: query_top + 2.0,
            caret_h: query_line - 4.0,
            caret_visible: self.caret_visible,
            rows,
            first_visible: self.scroll,
            visible_rows: self.viewport_rows,
            list_area: [0.0, list_top, width, list_h],
            status,
            status_text,
            error_text,
            error_rect: [0.0, height - BANNER_H, width, BANNER_H],
        });
        self.layout.as_ref().expect("just set")
    }

    /// Layout from the last [`compute_layout`](Self::compute_layout) call.
    pub fn layout(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }

    /// Renders the full surface at `width x height` logical pixels.
    pub fn paint(&mut self, width: f32, height: f32) -> Pixmap {
        self.compute_layout(width, height);
        let layout = self.layout.clone().expect("just computed");
        let style = self.style.clone();
        let scale = self.scale;
        let device_w = (width * scale).ceil();
        let device_h = (height * scale).ceil();
        let mut pixmap =
            Pixmap::new(device_w as u32, device_h as u32).expect("surface size fits memory");

        // Query line: text and caret.
        let query_line = style.line_of(style.query_size);
        let query_top = QUERY_TOP + (QUERY_H - query_line) / 2.0;
        fill_rect(&mut pixmap, 0.0, 0.0, device_w, device_h, style.bg);
        self.engine.draw(
            &mut pixmap,
            &layout.query,
            PAD_X * scale,
            query_top * scale,
            style.spec(style.query_size),
            scale,
            style.fg,
        );
        if layout.caret_visible {
            fill_rect(
                &mut pixmap,
                layout.caret_x * scale,
                layout.caret_y * scale,
                CARET_W * scale,
                layout.caret_h * scale,
                style.accent,
            );
        }

        // Separator between the entry line and the results.
        let sep_y = QUERY_TOP + QUERY_H + SEP_GAP;
        fill_rect(
            &mut pixmap,
            PAD_X * scale,
            sep_y * scale,
            (width - 2.0 * PAD_X).max(0.0) * scale,
            scale.max(1.0),
            mix(style.bg, style.dim, 0.5),
        );

        let name_spec = style.spec(style.name_size);
        let small_spec = style.spec(style.small_size);
        for row in &layout.rows {
            if row.selected {
                fill_rounded(
                    &mut pixmap,
                    ROW_X * scale,
                    row.y * scale,
                    (width - 2.0 * ROW_X) * scale,
                    row.height * scale,
                    ROW_RADIUS * scale,
                    style.hover,
                );
            }

            let [icon_x, icon_y, icon_w, icon_h] = row.icon_rect;
            let icon_device = (icon_w * scale).round() as u32;
            if row.icon_found {
                let entry = &self.catalog.entries[self.results[row.index]];
                if let Some(icon) = self.icons.get(&entry.icon, icon_device) {
                    // draw_pixmap applies its transform to the position too,
                    // so draw at the origin with scale + translate composed
                    // by hand: device = icon_px * t + rect origin.
                    let t = icon_w * scale / icon.width() as f32;
                    let transform = Transform {
                        sx: t,
                        kx: 0.0,
                        ky: 0.0,
                        sy: t,
                        tx: icon_x * scale,
                        ty: icon_y * scale,
                    };
                    pixmap.draw_pixmap(0, 0, icon.as_ref(), &icon_paint(), transform, None);
                }
            } else {
                // Tile fallback: hover tile with the app's initial letter.
                fill_rounded(
                    &mut pixmap,
                    icon_x * scale,
                    icon_y * scale,
                    icon_w * scale,
                    icon_h * scale,
                    6.0 * scale,
                    style.hover,
                );
                let letter = row.tile_char.to_string();
                let letter_w = self.engine.width(&letter, name_spec, scale);
                self.engine.draw(
                    &mut pixmap,
                    &letter,
                    (icon_x + (icon_w - letter_w / scale) / 2.0) * scale,
                    (icon_y + (icon_h - style.line_of(style.name_size)) / 2.0) * scale,
                    name_spec,
                    scale,
                    style.fg,
                );
            }

            self.engine.draw(
                &mut pixmap,
                &row.name,
                row.name_x * scale,
                (row.y + (row.height - style.line_of(style.name_size)) / 2.0) * scale,
                name_spec,
                scale,
                style.fg,
            );
            if let Some(generic) = &row.generic {
                let generic_w = self.engine.width(generic, small_spec, scale);
                let x = (width - PAD_X - generic_w / scale).max(row.name_x);
                self.engine.draw(
                    &mut pixmap,
                    generic,
                    x * scale,
                    (row.y + (row.height - style.line_of(style.small_size)) / 2.0) * scale,
                    small_spec,
                    scale,
                    style.dim,
                );
            }
        }

        // Empty-state message, centered in the list area.
        if layout.rows.is_empty() && !layout.status_text.is_empty() {
            let status_w = self.engine.width(&layout.status_text, name_spec, scale);
            let x = ((width - status_w / scale) / 2.0).max(0.0);
            let y =
                layout.list_area[1] + (layout.list_area[3] - style.line_of(style.name_size)) / 2.0;
            self.engine.draw(
                &mut pixmap,
                &layout.status_text,
                x * scale,
                y * scale,
                name_spec,
                scale,
                style.dim,
            );
        }

        // Launch-error banner along the bottom edge.
        if let Some(error) = &layout.error_text {
            let [_, y, _, h] = layout.error_rect;
            fill_rect(
                &mut pixmap,
                0.0,
                y * scale,
                device_w,
                h * scale,
                mix(style.bg, style.urgent, 0.15),
            );
            self.engine.draw(
                &mut pixmap,
                error,
                PAD_X * scale,
                (y + (BANNER_H - style.line_of(style.small_size)) / 2.0) * scale,
                small_spec,
                scale,
                style.urgent,
            );
        }

        pixmap
    }
}

/// Opaque fill of a device-pixel rect.
fn fill_rect(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Rgba) {
    let Some(rect) = tiny_skia::Rect::from_xywh(x, y, w, h) else {
        return;
    };
    pixmap.fill_rect(rect, &solid_paint(color), Transform::identity(), None);
}

/// Rounded-rect path (cubic corner constant for a circular quadrant).
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    const K: f32 = 0.552_284_75;
    let k = r * K;
    let (x0, y0) = (x, y);
    let (x1, y1) = (x + w, y + h);
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(x0 + r, y0);
    pb.line_to(x1 - r, y0);
    pb.cubic_to(x1 - r + k, y0, x1, y0 + r - k, x1, y0 + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x0 + r, y1);
    pb.cubic_to(x0 + r - k, y1, x0, y1 - r + k, x0, y1 - r);
    pb.line_to(x0, y0 + r);
    pb.cubic_to(x0, y0 + r - k, x0 + r - k, y0, x0 + r, y0);
    pb.close();
    pb.finish()
}

/// Opaque fill of a device-pixel rounded rect.
fn fill_rounded(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Rgba) {
    let Some(path) = rounded_rect(x, y, w, h, r) else {
        return;
    };
    pixmap.fill_path(
        &path,
        &solid_paint(color),
        tiny_skia::FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn solid_paint(color: Rgba) -> Paint<'static> {
    Paint {
        shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..Paint::default()
    }
}

fn icon_paint() -> PixmapPaint {
    PixmapPaint {
        quality: tiny_skia::FilterQuality::Bilinear,
        ..PixmapPaint::default()
    }
}

/// Blends `tint` over `base` at coverage `t` (0..1) into an opaque color.
fn mix(base: Rgba, tint: Rgba, t: f32) -> Rgba {
    let channel = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    [
        channel(base[0], tint[0]),
        channel(base[1], tint[1]),
        channel(base[2], tint[2]),
        0xff,
    ]
}
