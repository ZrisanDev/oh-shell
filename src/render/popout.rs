//! F16 T3 (S1): the rail popouts' pages — audio, active window, tray menu.
//!
//! The reference `popouts/` family: [`Content::Audio`] restates
//! `AudioPopout.qml` (output rows, input rows, the volume title with the
//! percentage or "muted", and the live slider — no "Open settings": the
//! detach lands with a later task); [`Content::ActiveWindow`] restates
//! `ActiveWindow.qml` minus its live screencast preview (out of scope —
//! the icon, full title and app id stay); [`Content::Menu`] restates
//! `TrayMenu.qml`'s level-at-a-time rows (a submenu row pushes the view,
//! a Back row pops it).
//!
//! Like every render module this one is surface-agnostic: [`layout_popout`]
//! is pure geometry for hit testing, [`paint_popout`] draws onto any
//! page-sized pixmap at any scale and returns the same layout
//! (page-local, the controls pages' convention — the caller composites
//! it masked to the eased shown box and translates the layout into its
//! strip). The page carries no paper: the drawer body's lit paper comes
//! from `frame::paint_strip`'s notch bite, exactly the relationship the
//! controls pages have with their strips.

use crate::audio::{Device, DeviceEntry};
use crate::menu::MenuTree;

use super::{
    dimmed, draw_icon, fill_circle, fill_rounded, rgba, stroke_polyline, BarConfig, Rect,
    TextEngine, TextSpec,
};

// --- pinned reference measurements --------------------------------------

/// The audio/active-window page width (the reference `sizes.bar.audioWidth`
/// slot; wide enough for one-line device descriptions).
pub const WIDTH: f32 = 280.0;
/// The tray-menu page width (the reference `sizes.bar.trayMenuWidth` slot).
pub const MENU_WIDTH: f32 = 250.0;
/// The reference `Tokens.padding.large` wrap on every side.
pub const PAD: f32 = 16.0;
/// One device/menu row.
pub const ROW_H: f32 = 32.0;
/// A section title's line.
pub const TITLE_H: f32 = 22.0;
/// The gap between sections (the reference `spacing.medium`).
pub const GAP: f32 = 10.0;
/// The volume slider's groove height.
pub const SLIDER_H: f32 = 14.0;
/// The groove's full-row press band (the level rows' rule: a 14px groove
/// is no pointer target; the band takes the row).
pub const SLIDER_BAND_H: f32 = 24.0;
/// The active window row's height: icon box on the left, title over app id.
pub const WINDOW_ROW_H: f32 = 56.0;
/// The radio dot's diameter.
pub const RADIO: f32 = 10.0;
/// The active window's icon box.
pub const WINDOW_ICON: f32 = 36.0;

/// What the drawn page shows — decided by the wiring from live state.
#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    /// The reference AudioPopout: both device sections, the volume title,
    /// the live slider.
    Audio {
        sinks: Vec<DeviceEntry>,
        sources: Vec<DeviceEntry>,
        /// The default sink's name (the checked output row).
        default_sink: Option<String>,
        /// The default source's name (the checked input row).
        default_source: Option<String>,
        /// The default sink's linear volume (the title and the slider).
        volume: Option<f64>,
        muted: bool,
        available: bool,
    },
    /// The reference ActiveWindow, minus its live screencast preview
    /// (out of scope — reported as a gap): icon, full title, app id.
    ActiveWindow {
        icon: Option<tiny_skia::Pixmap>,
        title: String,
        app_id: String,
    },
    /// A menu-less tray item's hover tip (F17 T6 S6): the item's SNI
    /// Title in a single tooltip row. No interactive slots.
    TrayTip { title: String },
    /// One tray item's DBusMenu, navigated to `path`'s level.
    Menu { tree: MenuTree, path: Vec<u32> },
}

/// One menu row's data as drawn (flattened one level).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuRowData {
    pub id: u32,
    pub label: String,
    pub enabled: bool,
    pub submenu: bool,
}

/// The menu's children at `path`'s level, separators skipped (the
/// floating menu's own rule) and runaway labels elided.
pub fn menu_rows(tree: &MenuTree, path: &[u32]) -> Vec<MenuRowData> {
    fn separator(node: &MenuTree) -> bool {
        node.label.is_empty() && node.children.is_empty()
    }
    let mut node = tree;
    for id in path {
        match node.find(*id) {
            Some(found) => node = found,
            None => return Vec::new(), // a stale path answers nothing
        }
    }
    const MAX_LABEL_CHARS: usize = 120;
    node.children
        .iter()
        .filter(|child| !separator(child))
        .map(|child| {
            let mut label = child.label.clone();
            if label.chars().count() > MAX_LABEL_CHARS {
                label = label.chars().take(MAX_LABEL_CHARS).collect::<String>() + "…";
            }
            MenuRowData {
                id: child.id,
                label,
                enabled: child.enabled,
                submenu: child.opens_submenu(),
            }
        })
        .collect()
}

/// What one press on the drawn page means.
#[derive(Clone, Debug, PartialEq)]
pub enum Slot {
    /// A device radio row: make this device the default for its kind.
    Device { device: Device, name: String },
    /// A menu leaf: send the DBusMenu click.
    Menu { id: u32 },
    /// The menu's Back row: pop one path level.
    Back,
}

/// One hit-testable row, page-local.
#[derive(Clone, Debug, PartialEq)]
pub struct PopoutRow {
    pub rect: Rect,
    pub slot: Slot,
}

/// The drawn page's hit layout, page-local (the caller translates into
/// strip coordinates like every page's published hits).
#[derive(Clone, Debug, PartialEq)]
pub struct PopoutLayout {
    pub rows: Vec<PopoutRow>,
    /// The volume slider: `(groove, band)` — presses resolve their
    /// fraction across the groove; the band is the full-row target.
    pub slider: Option<(Rect, Rect)>,
}

/// The volume title one audio page shows: `Volume (muted)` while muted,
/// the rounded percentage when a live volume exists, a plain `Volume`
/// when nothing trustworthy is known (never an invented number).
pub fn volume_title(volume: Option<f64>, muted: bool, available: bool) -> String {
    if !available {
        return "Volume".to_string();
    }
    if muted {
        return "Volume (muted)".to_string();
    }
    match volume {
        Some(volume) => format!("Volume ({}%)", (volume * 100.0).round() as i64),
        None => "Volume".to_string(),
    }
}

/// The page's measured box `(width, height)` for the drawer spans — the
/// same measure-at-content rule the launcher's rows follow.
pub fn page_size(content: &Content) -> (f32, f32) {
    match content {
        Content::Audio { sinks, sources, .. } => (
            WIDTH,
            PAD
                + TITLE_H
                + sinks.len() as f32 * ROW_H
                + GAP
                + TITLE_H
                + sources.len() as f32 * ROW_H
                + GAP
                + TITLE_H
                + SLIDER_H
                + PAD,
        ),
        Content::ActiveWindow { .. } => (WIDTH, WINDOW_ROW_H + 2.0 * PAD),
        Content::TrayTip { .. } => (WIDTH, PAD * 2.0 + ROW_H),
        Content::Menu { tree, path } => {
            let rows = menu_rows(tree, path).len();
            let back = (!path.is_empty()) as usize;
            (MENU_WIDTH, PAD * 2.0 + (rows + back) as f32 * ROW_H)
        }
    }
}

/// The audio page's slider geometry, page-local: the groove centered in
/// its full-width press band. Split out so layout and tests share it.
fn audio_slider_at(y: f32) -> (Rect, Rect) {
    (
        (PAD, y, WIDTH - 2.0 * PAD, SLIDER_H),
        (0.0, y - (SLIDER_BAND_H - SLIDER_H) / 2.0, WIDTH, SLIDER_BAND_H),
    )
}

/// The page's layout for one frame: pure geometry, no painting.
pub fn layout_popout(content: &Content) -> PopoutLayout {
    let mut rows = Vec::new();
    let mut slider = None;
    let mut y = PAD;
    match content {
        Content::Audio { sinks, sources, .. } => {
            y += TITLE_H; // "Output device"
            for entry in sinks {
                rows.push(PopoutRow {
                    rect: (0.0, y, WIDTH, ROW_H),
                    slot: Slot::Device { device: Device::Output, name: entry.name.clone() },
                });
                y += ROW_H;
            }
            y += GAP + TITLE_H; // "Input device"
            for entry in sources {
                rows.push(PopoutRow {
                    rect: (0.0, y, WIDTH, ROW_H),
                    slot: Slot::Device { device: Device::Mic, name: entry.name.clone() },
                });
                y += ROW_H;
            }
            y += GAP + TITLE_H; // the volume title
            let (groove, band) = audio_slider_at(y);
            slider = Some((groove, band));
        }
        Content::ActiveWindow { .. } => {}
        Content::TrayTip { .. } => {}
        Content::Menu { tree, path } => {
            if !path.is_empty() {
                rows.push(PopoutRow { rect: (0.0, y, MENU_WIDTH, ROW_H), slot: Slot::Back });
                y += ROW_H;
            }
            for row in menu_rows(tree, path) {
                rows.push(PopoutRow {
                    rect: (0.0, y, MENU_WIDTH, ROW_H),
                    slot: Slot::Menu { id: row.id },
                });
                y += ROW_H;
            }
        }
    }
    PopoutLayout { rows, slider }
}

/// Paints the page into `pixmap` (the page box in device px, the width ×
/// height [`page_size`] measured) at `scale`, and returns the page-local
/// hit layout. The paper lives under the page (the frame strip's notch
/// bite), so the page draws only its rows, title and slider.
pub fn paint_popout(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    content: &Content,
    config: &BarConfig,
    scale: f32,
) -> PopoutLayout {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let theme = &config.theme;
    let ctx = config.document.eval_context().ok();
    let token = |name: &str| -> Option<crate::theme::Rgba> {
        ctx.as_ref().and_then(|ctx| ctx.token(name)).and_then(crate::config::Value::as_color)
    };
    let pill = token("pill").unwrap_or(theme.card);
    let accent_deep = token("accent_deep").unwrap_or(theme.accent);
    let umber = token("umber").unwrap_or(theme.muted);
    let sans = row_spec(config);
    let layout = layout_popout(content);

    match content {
        Content::Audio { sinks, sources, default_sink, default_source, volume, muted, available } => {
            let mut y = PAD;
            draw_text(pixmap, engine, "Output device", PAD * scale, y * scale, &sans, scale, rgba(theme.fg));
            y += TITLE_H;
            for (index, entry) in sinks.iter().enumerate() {
                let selected = default_sink.as_deref() == Some(entry.name.as_str());
                draw_device_row(
                    pixmap,
                    engine,
                    &sans,
                    scale,
                    theme,
                    pill,
                    accent_deep,
                    entry,
                    selected,
                    layout.rows[index].rect,
                    device_text_max(),
                );
                y += ROW_H;
            }
            y += GAP;
            draw_text(pixmap, engine, "Input device", PAD * scale, y * scale, &sans, scale, rgba(theme.fg));
            y += TITLE_H;
            for (index, entry) in sources.iter().enumerate() {
                let selected = default_source.as_deref() == Some(entry.name.as_str());
                draw_device_row(
                    pixmap,
                    engine,
                    &sans,
                    scale,
                    theme,
                    pill,
                    accent_deep,
                    entry,
                    selected,
                    layout.rows[sinks.len() + index].rect,
                    device_text_max(),
                );
                y += ROW_H;
            }
            y += GAP;
            // The live volume title above the slider (the reference's
            // `Volume (%1%)` / `Volume (muted)` over its StyledSlider).
            let title = volume_title(*volume, *muted, *available);
            draw_text(pixmap, engine, &title, PAD * scale, y * scale, &sans, scale, rgba(theme.fg));
            y += TITLE_H;
            let (groove, _) = audio_slider_at(y);
            let (gx, gy, gw, gh) = groove;
            fill_rounded(pixmap, gx * scale, gy * scale, gw * scale, gh * scale, gh / 2.0 * scale, rgba(pill));
            if let Some(fraction) = volume.map(|v| v.clamp(0.0, 1.0) as f32) {
                if fraction > 0.0 {
                    fill_rounded(
                        pixmap,
                        gx * scale,
                        gy * scale,
                        gw * fraction * scale,
                        gh * scale,
                        gh / 2.0 * scale,
                        rgba(umber),
                    );
                }
                fill_circle(
                    pixmap,
                    (gx + gw * fraction) * scale,
                    (gy + gh / 2.0) * scale,
                    8.0 * scale,
                    rgba(accent_deep),
                );
            }
        }
        Content::ActiveWindow { icon, title, app_id } => {
            // The app icon (or a neutral placeholder disc) beside the
            // full title over the app id — the reference detailsRow,
            // no screencast preview.
            let y = PAD;
            match icon {
                Some(icon) => draw_icon(
                    pixmap,
                    icon,
                    crate::layout::Rect::new(PAD * scale, y * scale, WINDOW_ICON * scale, WINDOW_ICON * scale),
                    scale,
                ),
                None => fill_circle(
                    pixmap,
                    (PAD + WINDOW_ICON / 2.0) * scale,
                    (y + WINDOW_ICON / 2.0) * scale,
                    (WINDOW_ICON / 2.0 - 2.0) * scale,
                    rgba(pill),
                ),
            }
            let tx = PAD + WINDOW_ICON + 12.0;
            let max_w = WIDTH - tx - PAD;
            let title_line = elide(engine, title, &sans, scale, max_w);
            let app_line = elide(engine, app_id, &sans, scale, max_w);
            draw_text(
                pixmap,
                engine,
                &title_line,
                tx * scale,
                (y + 2.0) * scale,
                &sans,
                scale,
                rgba(theme.fg),
            );
            draw_text(
                pixmap,
                engine,
                &app_line,
                tx * scale,
                (y + 2.0 + sans.line_height) * scale,
                &sans,
                scale,
                rgba(theme.muted),
            );
        }
        Content::TrayTip { title } => {
            // The tip row: the item's SNI Title, vertically centered —
            // the reference's tray tooltip line (its icon rides the rail
            // chip the pointer is already on). Long titles elide like
            // every other popout label.
            let title_line = elide(engine, title, &sans, scale, WIDTH - 2.0 * PAD);
            draw_text(
                pixmap,
                engine,
                &title_line,
                PAD * scale,
                (PAD + (ROW_H - sans.line_height) / 2.0) * scale,
                &sans,
                scale,
                rgba(theme.fg),
            );
        }
        Content::Menu { tree, path } => {
            let rows = menu_rows(tree, path);
            let mut y = PAD;
            if !path.is_empty() {
                // The Back row: a left chevron and its label.
                let cx = (PAD + 8.0) * scale;
                let cy = (y + ROW_H / 2.0) * scale;
                stroke_polyline(
                    pixmap,
                    &[
                        (cx + 3.0 * scale, cy - 4.0 * scale),
                        (cx - 3.0 * scale, cy),
                        (cx + 3.0 * scale, cy + 4.0 * scale),
                    ],
                    1.6 * scale,
                    rgba(theme.fg),
                );
                draw_text(
                    pixmap,
                    engine,
                    "Back",
                    (PAD + 20.0) * scale,
                    (y + (ROW_H - sans.line_height) / 2.0) * scale,
                    &sans,
                    scale,
                    rgba(theme.fg),
                );
                y += ROW_H;
            }
            for row in &rows {
                let label_color = if row.enabled { rgba(theme.fg) } else { dimmed(theme.muted) };
                let baseline = (y + (ROW_H - sans.line_height) / 2.0) * scale;
                // Rows never run past the page: the chevron keeps its own
                // band, the reference's TextMetrics elide.
                let max_label = MENU_WIDTH - 2.0 * PAD - if row.submenu { 16.0 } else { 0.0 };
                let label = elide(engine, &row.label, &sans, scale, max_label);
                draw_text(pixmap, engine, &label, PAD * scale, baseline, &sans, scale, label_color);
                if row.submenu {
                    // The right chevron (the reference's expand affordance).
                    let cx = (MENU_WIDTH - PAD - 8.0) * scale;
                    let cy = (y + ROW_H / 2.0) * scale;
                    stroke_polyline(
                        pixmap,
                        &[
                            (cx - 3.0 * scale, cy - 4.0 * scale),
                            (cx + 3.0 * scale, cy),
                            (cx - 3.0 * scale, cy + 4.0 * scale),
                        ],
                        1.6 * scale,
                        label_color,
                    );
                }
                y += ROW_H;
            }
        }
    }
    layout
}

/// Draws one text line (device px; the engine works in buffer pixels).
#[allow(clippy::too_many_arguments)]
fn draw_text(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    text: &str,
    x: f32,
    y: f32,
    spec: &TextSpec,
    scale: f32,
    color: [u8; 4],
) {
    engine.draw_text(pixmap, text, x, y, *spec, scale, color);
}

/// One device radio row: the dot (ring when selected, the reference's
/// radio button) and the description text.
#[allow(clippy::too_many_arguments)]
fn draw_device_row(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    sans: &TextSpec,
    scale: f32,
    theme: &crate::theme::Theme,
    pill: crate::theme::Rgba,
    accent_deep: crate::theme::Rgba,
    entry: &DeviceEntry,
    selected: bool,
    rect: Rect,
    max_text: f32,
) {
    let (_, ry, _, rh) = rect;
    let cy = (ry + rh / 2.0) * scale;
    let dot_cx = (PAD + RADIO / 2.0) * scale;
    let ring = if selected { accent_deep } else { pill };
    fill_circle(pixmap, dot_cx, cy, RADIO / 2.0 * scale, rgba(ring));
    if selected {
        fill_circle(pixmap, dot_cx, cy, RADIO / 4.0 * scale, rgba(theme.bg));
    }
    let text_x = (PAD + RADIO + 10.0) * scale;
    let text_y = (ry + (rh - sans.line_height) / 2.0) * scale;
    // Long real-world device descriptions elide to the page, never past it.
    let label = elide(engine, &entry.description, sans, scale, max_text);
    draw_text(pixmap, engine, &label, text_x, text_y, sans, scale, rgba(theme.fg));
}

/// The text style every popout row shares.
fn row_spec<'a>(config: &'a BarConfig) -> TextSpec<'a> {
    TextSpec {
        family: &config.document.desktop.fonts.sans,
        size: 13.0,
        line_height: 13.0 * 1.45,
    }
}

/// A device row's text budget: the page minus its radio dot, gap and pad.
fn device_text_max() -> f32 {
    WIDTH - (PAD + RADIO + 10.0) - PAD
}

/// Elides `text` to fit `max` logical px at `scale` (the rotated title's
/// own rule).
fn elide(engine: &mut TextEngine, text: &str, spec: &TextSpec, scale: f32, max: f32) -> String {
    if engine.measure(text, *spec, scale) <= max {
        return text.to_string();
    }
    let limit = (max - 2.0).max(1.0);
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len().saturating_sub(2);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        if engine.measure(&candidate, *spec, scale) <= limit {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut fitted: String = chars[..lo].iter().collect();
    fitted.push('…');
    fitted
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::DeviceEntry;

    fn entry(name: &str, description: &str) -> DeviceEntry {
        DeviceEntry { name: name.to_string(), description: description.to_string() }
    }

    fn audio_content() -> Content {
        Content::Audio {
            sinks: vec![entry("sink.a", "Built-in Audio"), entry("sink.b", "Headset")],
            sources: vec![entry("src.a", "Mono Fallback")],
            default_sink: Some("sink.b".into()),
            default_source: Some("src.a".into()),
            volume: Some(0.5417),
            muted: false,
            available: true,
        }
    }

    #[test]
    fn the_volume_title_follows_the_reference_wording() {
        assert_eq!(volume_title(Some(0.5417), false, true), "Volume (54%)");
        assert_eq!(volume_title(Some(0.5), true, true), "Volume (muted)");
        // Nothing trustworthy: a plain title, never an invented number.
        assert_eq!(volume_title(None, false, true), "Volume");
        assert_eq!(volume_title(Some(0.5), false, false), "Volume");
    }

    #[test]
    fn long_device_and_menu_labels_elide_to_the_page() {
        // S11: real-world device descriptions and tray labels are longer
        // than the popout; every row elides to its text budget instead of
        // running past the page.
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        let config = BarConfig::new(doc).expect("the preset resolves");
        let mut engine = TextEngine::new();
        let sans = row_spec(&config);
        let device_max = device_text_max();
        for text in [
            "Built-in Audio Analog Stereo Output (Corsair Virtuoso RGB Wireless XT High Fidelity)",
            "Yeti Stereo Microphone Analog Stereo Input (Blue Microphones)",
        ] {
            let fitted = elide(&mut engine, text, &sans, 1.0, device_max);
            assert!(fitted.ends_with('…'), "elided: {fitted}");
            assert!(
                engine.measure(&fitted, sans, 1.0) <= device_max,
                "{fitted} fits {device_max}"
            );
        }
        let menu_max = MENU_WIDTH - 2.0 * PAD - 16.0;
        let fitted = elide(
            &mut engine,
            "12 actualizaciones disponibles (linux, rust, firefox, mesa, cachy-update)",
            &sans,
            1.0,
            menu_max,
        );
        assert!(fitted.ends_with('…'));
        assert!(engine.measure(&fitted, sans, 1.0) <= menu_max);
        // A short label is untouched.
        assert_eq!(elide(&mut engine, "Headset", &sans, 1.0, device_max), "Headset");

        // The painted rows respect the same budget: no ink past the text
        // area's right edge (the overflow S11 reported).
        let ink_after = |pixmap: &tiny_skia::Pixmap, row: Rect, from_x: f32| {
            let mut ink = 0;
            for y in row.1 as u32..(row.1 + row.3) as u32 {
                for x in from_x as u32..pixmap.width() {
                    if pixmap.pixel(x, y).is_some_and(|pixel| pixel.alpha() > 0) {
                        ink += 1;
                    }
                }
            }
            ink
        };
        let long_audio = Content::Audio {
            sinks: vec![entry(
                "sink.long",
                "Built-in Audio Analog Stereo Output (Corsair Virtuoso RGB Wireless XT High Fidelity)",
            )],
            sources: vec![entry(
                "src.long",
                "Yeti Stereo Microphone Analog Stereo Input (Blue Microphones)",
            )],
            default_sink: None,
            default_source: None,
            volume: Some(0.5),
            muted: false,
            available: true,
        };
        let (w, h) = page_size(&long_audio);
        let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32).expect("audio canvas");
        let layout = paint_popout(&mut pixmap, &mut engine, &long_audio, &config, 1.0);
        for row in &layout.rows {
            assert_eq!(
                ink_after(&pixmap, row.rect, PAD + RADIO + 10.0 + device_max + 3.0),
                0,
                "the device label never runs past its budget"
            );
        }
        let long_menu = Content::Menu {
            tree: MenuTree {
                id: 0,
                children: vec![MenuTree {
                    id: 1,
                    label: "12 actualizaciones disponibles (linux, rust, firefox, mesa, cachy-update)"
                        .into(),
                    enabled: true,
                    submenu: false,
                    children: Vec::new(),
                }],
                ..Default::default()
            },
            path: Vec::new(),
        };
        let (w, h) = page_size(&long_menu);
        let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32).expect("menu canvas");
        let layout = paint_popout(&mut pixmap, &mut engine, &long_menu, &config, 1.0);
        // A plain row's budget is the page minus its pads (no chevron).
        assert_eq!(
            ink_after(
                &pixmap,
                layout.rows[0].rect,
                PAD + (MENU_WIDTH - 2.0 * PAD) + 3.0
            ),
            0,
            "the menu label never runs past its budget"
        );
    }

    #[test]
    fn the_audio_page_measures_its_rows_title_and_slider() {
        let (w, h) = page_size(&audio_content());
        assert_eq!(w, WIDTH);
        // 2 sinks + 1 source rows, three titles, pad/gap wrap.
        let expected = PAD
            + TITLE_H
            + 2.0 * ROW_H
            + GAP + TITLE_H
            + ROW_H
            + GAP + TITLE_H
            + SLIDER_H
            + PAD;
        assert_eq!(h, expected);
    }

    #[test]
    fn the_audio_layout_orders_device_rows_and_the_slider_band() {
        let layout = layout_popout(&audio_content());
        assert_eq!(layout.rows.len(), 3);
        // Output rows first, then inputs (the reference's sections).
        assert_eq!(
            layout.rows[0].slot,
            Slot::Device { device: Device::Output, name: "sink.a".into() }
        );
        assert_eq!(
            layout.rows[1].slot,
            Slot::Device { device: Device::Output, name: "sink.b".into() }
        );
        assert_eq!(
            layout.rows[2].slot,
            Slot::Device { device: Device::Mic, name: "src.a".into() }
        );
        // The band is a full-width row target around the groove.
        let (groove, band) = layout.slider.expect("the audio page carries a slider");
        assert_eq!(groove.0, PAD);
        assert_eq!(groove.2, WIDTH - 2.0 * PAD);
        assert_eq!(band.0, 0.0);
        assert_eq!(band.2, WIDTH);
        assert!(band.1 <= groove.1 && band.1 + band.3 >= groove.1 + groove.3);
    }

    #[test]
    fn the_active_window_page_carries_no_rows_and_a_fixed_box() {
        let content = Content::ActiveWindow {
            icon: None,
            title: "oh-shell — cargo test".into(),
            app_id: "kitty".into(),
        };
        let layout = layout_popout(&content);
        assert!(layout.rows.is_empty(), "the page is informational");
        assert!(layout.slider.is_none());
        assert_eq!(page_size(&content), (WIDTH, WINDOW_ROW_H + 2.0 * PAD));
    }

    fn menu_tree() -> MenuTree {
        MenuTree {
            id: 0,
            children: vec![
                MenuTree {
                    id: 1,
                    label: "Open".into(),
                    enabled: true,
                    submenu: false,
                    children: Vec::new(),
                },
                // A separator: no label, no children.
                MenuTree { id: 9, label: String::new(), enabled: true, submenu: false, children: Vec::new() },
                MenuTree {
                    id: 2,
                    label: "Outputs".into(),
                    enabled: true,
                    submenu: true,
                    children: vec![MenuTree {
                        id: 21,
                        label: "Headphones".into(),
                        enabled: true,
                        submenu: false,
                        children: Vec::new(),
                    }],
                },
                MenuTree {
                    id: 3,
                    label: "Gone".into(),
                    enabled: false,
                    submenu: false,
                    children: Vec::new(),
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn menu_rows_flatten_one_level_and_skip_separators() {
        let tree = menu_tree();
        let rows = menu_rows(&tree, &[]);
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(rows[1].submenu, "Outputs opens a submenu");
        assert!(!rows[2].enabled, "disabled rows stay dimmed");
        // One level down: the submenu's children.
        let rows = menu_rows(&tree, &[2]);
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), vec![21]);
        // A stale path answers nothing (fail-closed, the drawn rows' rule).
        assert!(menu_rows(&tree, &[99]).is_empty());
    }

    #[test]
    fn the_menu_layout_pushes_a_back_row_only_below_the_root() {
        let tree = menu_tree();
        let root = layout_popout(&Content::Menu { tree: tree.clone(), path: Vec::new() });
        assert!(root.rows.iter().all(|row| row.slot != Slot::Back), "the root has no Back");
        let sub = layout_popout(&Content::Menu { tree, path: vec![2] });
        assert_eq!(sub.rows.first().map(|row| row.slot.clone()), Some(Slot::Back));
        assert_eq!(sub.rows.len(), 2, "Back + the one child");
        let (_, height) = page_size(&Content::Menu { tree: menu_tree(), path: vec![2] });
        assert_eq!(height, PAD * 2.0 + 2.0 * ROW_H);
    }

    #[test]
    fn the_pages_paint_their_rows_and_stay_in_bounds() {
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        let config = BarConfig::new(doc).expect("the preset resolves");
        let mut engine = TextEngine::new();
        // The audio page: device rows, a volume title, a filled slider.
        let (w, h) = page_size(&audio_content());
        let mut pixmap = tiny_skia::Pixmap::new((w * 2.0) as u32, (h * 2.0) as u32)
            .expect("the audio canvas");
        let layout = paint_popout(&mut pixmap, &mut engine, &audio_content(), &config, 2.0);
        assert_eq!(layout.rows.len(), 3, "the painted layout matches the plan");
        let (_, gy, gw, _) = layout.slider.expect("slider").0;
        let mut ink = 0;
        for x in 0..pixmap.width() {
            if let Some(pixel) = pixmap.pixel(x, ((gy + 7.0) * 2.0) as u32) {
                if pixel.alpha() > 0 {
                    ink += 1;
                }
            }
        }
        assert!(ink > 0, "the slider groove paints");
        assert!(gw > 0.0);

        // The menu page: rows with a back row and chevrons.
        let (w, h) = page_size(&Content::Menu { tree: menu_tree(), path: vec![2] });
        let mut pixmap =
            tiny_skia::Pixmap::new(w as u32, h as u32).expect("the menu canvas");
        let layout = paint_popout(
            &mut pixmap,
            &mut engine,
            &Content::Menu { tree: menu_tree(), path: vec![2] },
            &config,
            1.0,
        );
        assert_eq!(layout.rows.len(), 2);
        let mut ink = 0;
        for y in 0..pixmap.height() {
            for x in 0..pixmap.width() {
                if let Some(pixel) = pixmap.pixel(x, y) {
                    if pixel.alpha() > 0 {
                        ink += 1;
                    }
                }
            }
        }
        assert!(ink > 0, "the menu page paints its rows");

        // The active window page: icon placeholder and both text lines.
        let content = Content::ActiveWindow {
            icon: None,
            title: "oh-shell — cargo test".into(),
            app_id: "kitty".into(),
        };
        let (w, h) = page_size(&content);
        let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32).expect("the window canvas");
        paint_popout(&mut pixmap, &mut engine, &content, &config, 1.0);
        let mut ink = 0;
        for y in 0..pixmap.height() {
            for x in 0..pixmap.width() {
                if let Some(pixel) = pixmap.pixel(x, y) {
                    if pixel.alpha() > 0 {
                        ink += 1;
                    }
                }
            }
        }
        assert!(ink > 0, "the active window page paints");
    }

    #[test]
    fn the_tray_tip_paints_the_item_title_in_one_row() {
        // F17 T6 S6: a menu-less tray item (the live session's
        // Cachy-Update) opens a hover tip — the item's Title in a single
        // tooltip row, no interactive slots, long titles elided.
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        let config = BarConfig::new(doc).expect("the preset resolves");
        let mut engine = TextEngine::new();
        let content = Content::TrayTip { title: "Cachy-Update".into() };
        // One row, one card: the page is a single ROW_H between pads,
        // and layout exposes no pressable slots.
        assert_eq!(page_size(&content), (WIDTH, PAD * 2.0 + ROW_H));
        let layout = layout_popout(&content);
        assert!(layout.rows.is_empty(), "a tip has no pressable rows");
        assert!(layout.slider.is_none(), "a tip has no slider");
        let (w, h) = page_size(&content);
        let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32).expect("the tip canvas");
        paint_popout(&mut pixmap, &mut engine, &content, &config, 1.0);
        let ink = |p: &tiny_skia::Pixmap| {
            let mut n = 0;
            for y in 0..p.height() {
                for x in 0..p.width() {
                    if p.pixel(x, y).is_some_and(|pixel| pixel.alpha() > 0) {
                        n += 1;
                    }
                }
            }
            n
        };
        assert!(ink(&pixmap) > 20, "the tip paints the item title");
        // A long title elides to the page width like every other label.
        let long = Content::TrayTip {
            title: "Cachy-Update: 12 actualizaciones disponibles (linux, rust, firefox)".into(),
        };
        let (lw, lh) = page_size(&long);
        let mut long_pixmap = tiny_skia::Pixmap::new(lw as u32, lh as u32).expect("the long tip");
        paint_popout(&mut long_pixmap, &mut engine, &long, &config, 1.0);
        let mut ink_after_budget = 0;
        let budget = (WIDTH - PAD) as u32;
        for y in 0..long_pixmap.height() {
            for x in budget..long_pixmap.width() {
                if long_pixmap.pixel(x, y).is_some_and(|pixel| pixel.alpha() > 0) {
                    ink_after_budget += 1;
                }
            }
        }
        assert_eq!(ink_after_budget, 0, "a long title never runs past the page");
    }
}
