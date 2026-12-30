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
    /// The power panel (F18 T1, S2/S3): the battery line (percentage
    /// and state, S2's hover ask) over the profile radio rows (S3's
    /// switcher). No battery drops the battery line; the panel never
    /// opens without either source.
    Power {
        battery: Option<crate::power::BatteryState>,
        /// The profile names in daemon order.
        profiles: Vec<String>,
        /// The active profile's name; the radio mark follows the
        /// daemon's truth, never a local guess.
        active: Option<String>,
    },
    /// One tray item's DBusMenu, navigated to `path`'s level.
    Menu { tree: MenuTree, path: Vec<u32> },
    /// The Wi-Fi panel (F18 T2, S4): the radio switch over the
    /// deduplicated network rows, or the password entry view while it
    /// is open. Unsupported (802.1X) rows draw without press slots —
    /// shown as not connectable from the shell.
    Wifi {
        /// NM's `WirelessEnabled` (the toggle row's state).
        enabled: bool,
        /// Deduplicated networks, strongest first.
        networks: Vec<crate::wifi::NetworkEntry>,
        /// The connect attempt's feedback line, while one runs.
        attempt: Option<crate::wifi::AttemptState>,
        /// The password entry view while it is open (replaces the
        /// list; the mask is precomputed — the password itself never
        /// reaches the render layer).
        entry: Option<WifiEntryView>,
    },
    /// The Bluetooth panel (F18 T3, S5): the radio switch over the
    /// device rows (BlueZ).
    Bluetooth {
        /// The snapshot (powered, discovering, the device rows).
        state: crate::bluetooth::BtState,
        /// The connect/pair attempt's feedback line, while one runs.
        attempt: Option<crate::bluetooth::AttemptState>,
    },
}

/// The password entry view as drawn: the network's name and the
/// DOTS-ONLY mask (the password itself never renders, never logs).
#[derive(Clone, Debug, PartialEq)]
pub struct WifiEntryView {
    pub ssid: String,
    pub mask: String,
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
    /// A profile radio row (F18 T1, S3): switch the active profile.
    Profile { name: String },
    /// A menu leaf: send the DBusMenu click.
    Menu { id: u32 },
    /// The menu's Back row: pop one path level.
    Back,
    /// F18 T2 (S4): the Wi-Fi radio switch row.
    WifiToggle,
    /// F18 T3 (S5): the Bluetooth radio switch row.
    BluetoothToggle,
    /// A Bluetooth device row's press. The row is identified by its
    /// OBJECT PATH (the display label can collide; the path never
    /// does). The wiring decides per row state: connected →
    /// disconnect, paired → connect, unpaired → pair.
    BluetoothRow { path: String },
    /// A network row's press. The row is identified by its RAW SSID
    /// bytes (the lossy display string can collide across distinct
    /// SSIDs; the raw bytes never do). The wiring decides per row
    /// state: connected → disconnect, saved → activate, open →
    /// add+activate, secured-unsaved → open the password entry.
    /// Unsupported rows never produce this slot (not connectable from
    /// the shell).
    NetworkPress { ssid_bytes: Vec<u8> },
    /// The entry view's submit row (Enter does the same).
    EntrySubmit,
    /// The entry view's cancel row (Escape does the same).
    EntryCancel,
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
        Content::Power { battery, profiles, .. } => (
            WIDTH,
            PAD
                + usize::from(battery.is_some()) as f32 * (TITLE_H + GAP)
                + usize::from(!profiles.is_empty()) as f32 * TITLE_H
                + profiles.len() as f32 * ROW_H
                + PAD,
        ),
        Content::Menu { tree, path } => {
            let rows = menu_rows(tree, path).len();
            let back = (!path.is_empty()) as usize;
            (MENU_WIDTH, PAD * 2.0 + (rows + back) as f32 * ROW_H)
        }
        Content::Bluetooth { state, attempt } => (
            WIDTH,
            PAD
                + ROW_H // the power switch
                + GAP
                + usize::from(attempt.is_some()) as f32 * (TITLE_H + GAP)
                + TITLE_H // "Devices"
                + state.devices.len() as f32 * ROW_H
                + PAD,
        ),
        Content::Wifi { networks, attempt, entry, .. } => match entry {
            Some(_) => (
                WIDTH,
                PAD
                    + TITLE_H // the SSID title
                    + GAP
                    + ROW_H // the masked field
                    + GAP
                    + 2.0 * ROW_H // submit + cancel
                    + PAD,
            ),
            None => (
                WIDTH,
                PAD
                    + ROW_H // the toggle row
                    + GAP
                    + usize::from(attempt.is_some()) as f32 * (TITLE_H + GAP)
                    + TITLE_H // "Networks"
                    + networks.len() as f32 * ROW_H
                    + PAD,
            ),
        },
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
        Content::Power { battery, profiles, .. } => {
            if battery.is_some() {
                y += TITLE_H + GAP; // the battery line
            }
            // S3's gate: a battery without a profile service shows the
            // battery line only — never a bare heading over zero rows.
            if !profiles.is_empty() {
                y += TITLE_H; // "Power profile"
                for name in profiles {
                    rows.push(PopoutRow {
                        rect: (0.0, y, WIDTH, ROW_H),
                        slot: Slot::Profile { name: name.clone() },
                    });
                    y += ROW_H;
                }
            }
        }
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
        Content::Bluetooth { state, attempt } => {
            rows.push(PopoutRow { rect: (0.0, y, WIDTH, ROW_H), slot: Slot::BluetoothToggle });
            y += ROW_H + GAP;
            if attempt.is_some() {
                y += TITLE_H + GAP; // the attempt line
            }
            y += TITLE_H; // "Devices"
            for device in &state.devices {
                // Every device row is pressable (the row decision
                // decides the meaning from BlueZ's own flags).
                rows.push(PopoutRow {
                    rect: (0.0, y, WIDTH, ROW_H),
                    slot: Slot::BluetoothRow { path: device.path.clone() },
                });
                y += ROW_H;
            }
        }
        Content::Wifi { networks, attempt, entry, .. } => match entry {
            Some(_) => {
                y += TITLE_H + GAP; // the SSID title
                y += ROW_H + GAP; // the masked field (no slot: display only)
                rows.push(PopoutRow { rect: (0.0, y, WIDTH, ROW_H), slot: Slot::EntrySubmit });
                y += ROW_H;
                rows.push(PopoutRow { rect: (0.0, y, WIDTH, ROW_H), slot: Slot::EntryCancel });
            }
            None => {
                rows.push(PopoutRow { rect: (0.0, y, WIDTH, ROW_H), slot: Slot::WifiToggle });
                y += ROW_H + GAP;
                if attempt.is_some() {
                    y += TITLE_H + GAP; // the attempt line
                }
                y += TITLE_H; // "Networks"
                for network in networks {
                    // Unsupported (802.1X/WEP) security: shown as not
                    // connectable from the shell — no press slot at all.
                    if crate::wifi::connectable(network.security) {
                        rows.push(PopoutRow {
                            rect: (0.0, y, WIDTH, ROW_H),
                            slot: Slot::NetworkPress { ssid_bytes: network.ssid_bytes.clone() },
                        });
                    }
                    y += ROW_H;
                }
            }
        },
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
        Content::Power { battery, profiles, active } => {
            // The battery line (S2: percentage and state) over the
            // "Power profile" title and the profile radio rows (S3).
            // The active profile's row carries the radio mark, the
            // device rows' convention.
            let mut y = PAD;
            if let Some(battery) = battery {
                let line = crate::power::battery_line(battery);
                draw_text(pixmap, engine, &line, PAD * scale, y * scale, &sans, scale, rgba(theme.fg));
                y += TITLE_H + GAP;
            }
            if !profiles.is_empty() {
                draw_text(pixmap, engine, "Power profile", PAD * scale, y * scale, &sans, scale, rgba(theme.fg));
                y += TITLE_H;
                for (index, name) in profiles.iter().enumerate() {
                    let selected = active.as_deref() == Some(name.as_str());
                    draw_profile_row(
                        pixmap,
                        engine,
                        &sans,
                        scale,
                        theme,
                        pill,
                        accent_deep,
                        &profile_label(name),
                        selected,
                        layout.rows[index].rect,
                    );
                }
            }
        }
        Content::Bluetooth { state, attempt } => {
            // S5: the power switch row over the device rows; every row
            // words its own action from BlueZ's flags (connected,
            // paired, tap to pair). The attempt line is never
            // optimistic: only BlueZ's own answer or signal draws it.
            let mut y = PAD;
            let switch = (WIDTH - PAD - 34.0, y, 34.0, 16.0);
            draw_text(
                pixmap,
                engine,
                "Bluetooth",
                PAD * scale,
                (y + (ROW_H - sans.line_height) / 2.0) * scale,
                &sans,
                scale,
                rgba(theme.fg),
            );
            draw_switch(pixmap, scale, switch, state.powered, rgba(pill), rgba(theme.accent));
            y += ROW_H + GAP;
            if let Some(attempt) = attempt {
                let line = match attempt.phase {
                    crate::bluetooth::AttemptPhase::InProgress => {
                        format!("Working on “{}”…", attempt.label)
                    }
                    // A deadline without a verdict is not a failure:
                    // BlueZ may still converge, so the row's own
                    // snapshot closes the story.
                    crate::bluetooth::AttemptPhase::TimedOut => format!(
                        "Still working on “{}” — the row updates when it settles",
                        attempt.label
                    ),
                    crate::bluetooth::AttemptPhase::Succeeded => {
                        format!("Done with “{}”", attempt.label)
                    }
                    crate::bluetooth::AttemptPhase::Failed(
                        crate::bluetooth::AttemptFailure::PairingUnsupported,
                    ) => format!(
                        "“{}” needs a PIN or passkey — not supported from the shell",
                        attempt.label
                    ),
                    crate::bluetooth::AttemptPhase::Failed(crate::bluetooth::AttemptFailure::Other) => {
                        format!("Could not connect to “{}”", attempt.label)
                    }
                };
                let failed = matches!(attempt.phase, crate::bluetooth::AttemptPhase::Failed(_));
                draw_text(
                    pixmap,
                    engine,
                    &line,
                    PAD * scale,
                    y * scale,
                    &sans,
                    scale,
                    rgba(if failed { theme.accent } else { umber }),
                );
                y += TITLE_H + GAP;
            }
            draw_text(
                pixmap,
                engine,
                "Devices",
                PAD * scale,
                y * scale,
                &sans,
                scale,
                rgba(umber),
            );
            y += TITLE_H;
            for device in &state.devices {
                let status = if device.connected {
                    "connected"
                } else if device.paired {
                    "paired"
                } else {
                    "tap to pair"
                };
                let label = elide(engine, &device.label, &sans, scale, WIDTH - 2.0 * PAD - 70.0);
                draw_text(
                    pixmap,
                    engine,
                    &label,
                    PAD * scale,
                    (y + (ROW_H - sans.line_height) / 2.0) * scale,
                    &sans,
                    scale,
                    rgba(theme.fg),
                );
                draw_text(
                    pixmap,
                    engine,
                    status,
                    (WIDTH - PAD - 66.0) * scale,
                    (y + (ROW_H - sans.line_height) / 2.0) * scale,
                    &sans,
                    scale,
                    rgba(if device.connected { theme.accent } else { umber }),
                );
                y += ROW_H;
            }
        }
        Content::Wifi { enabled, networks, attempt, entry } => {
            // S4: the radio switch row (or the password entry view)
            // over the "Networks" rows: signal bars, a security mark,
            // the connected check. Unsupported (802.1X/WEP) rows draw
            // dimmed with their tag and NO press slot — not connectable
            // from the shell.
            let mut y = PAD;
            match entry {
                Some(entry) => {
                    draw_text(
                        pixmap,
                        engine,
                        &format!("Password for “{}”", entry.ssid),
                        PAD * scale,
                        y * scale,
                        &sans,
                        scale,
                        rgba(theme.fg),
                    );
                    y += TITLE_H + GAP;
                    // The masked field: dots only — the password never
                    // renders, not even partially.
                    let field = (PAD, y, WIDTH - 2.0 * PAD, ROW_H);
                    fill_rounded(
                        pixmap,
                        field.0 * scale,
                        field.1 * scale,
                        field.2 * scale,
                        field.3 * scale,
                        (field.3 / 2.0) * scale,
                        rgba(pill),
                    );
                    draw_text(
                        pixmap,
                        engine,
                        if entry.mask.is_empty() { "" } else { &entry.mask },
                        (PAD + 12.0) * scale,
                        (y + (ROW_H - sans.line_height) / 2.0) * scale,
                        &sans,
                        scale,
                        rgba(theme.fg),
                    );
                    if entry.mask.is_empty() {
                        draw_text(
                            pixmap,
                            engine,
                            "type the password…",
                            (PAD + 12.0) * scale,
                            (y + (ROW_H - sans.line_height) / 2.0) * scale,
                            &sans,
                            scale,
                            rgba(umber),
                        );
                    }
                    y += ROW_H + GAP;
                    draw_text(
                        pixmap,
                        engine,
                        "Connect",
                        PAD * scale,
                        (y + (ROW_H - sans.line_height) / 2.0) * scale,
                        &sans,
                        scale,
                        rgba(theme.accent),
                    );
                    y += ROW_H;
                    draw_text(
                        pixmap,
                        engine,
                        "Cancel",
                        PAD * scale,
                        (y + (ROW_H - sans.line_height) / 2.0) * scale,
                        &sans,
                        scale,
                        rgba(umber),
                    );
                }
                None => {
                    // The toggle row: label + the switch glyph.
                    let switch = (WIDTH - PAD - 34.0, y, 34.0, 16.0);
                    draw_text(
                        pixmap,
                        engine,
                        "Wi-Fi",
                        PAD * scale,
                        (y + (ROW_H - sans.line_height) / 2.0) * scale,
                        &sans,
                        scale,
                        rgba(theme.fg),
                    );
                    draw_switch(pixmap, scale, switch, *enabled, rgba(pill), rgba(theme.accent));
                    y += ROW_H + GAP;
                    if let Some(attempt) = attempt {
                        let line = match attempt.phase {
                            crate::wifi::AttemptPhase::InProgress => {
                                format!("Connecting to “{}”…", attempt.ssid)
                            }
                            // A deadline without a verdict is not a
                            // failure: NM may still converge, so the
                            // row's own snapshot closes the story.
                            crate::wifi::AttemptPhase::TimedOut => format!(
                                "Still connecting to “{}” — the row updates when it settles",
                                attempt.ssid
                            ),
                            crate::wifi::AttemptPhase::Succeeded => {
                                format!("Connected to “{}”", attempt.ssid)
                            }
                            crate::wifi::AttemptPhase::Failed(
                                crate::wifi::AttemptFailure::SecretsRejected,
                            ) => format!(
                                "Could not connect to “{}” — check the password",
                                attempt.ssid
                            ),
                            crate::wifi::AttemptPhase::Failed(crate::wifi::AttemptFailure::Other) => {
                                format!("Could not connect to “{}”", attempt.ssid)
                            }
                        };
                        let color = matches!(
                            attempt.phase,
                            crate::wifi::AttemptPhase::Failed(_)
                        );
                        draw_text(
                            pixmap,
                            engine,
                            &line,
                            PAD * scale,
                            y * scale,
                            &sans,
                            scale,
                            rgba(if color { theme.accent } else { umber }),
                        );
                        y += TITLE_H + GAP;
                    }
                    draw_text(pixmap, engine, "Networks", PAD * scale, y * scale, &sans, scale, rgba(theme.fg));
                    y += TITLE_H;
                    if networks.is_empty() {
                        let empty = if *enabled {
                            "No networks found"
                        } else {
                            "Wi-Fi is off"
                        };
                        draw_text(
                            pixmap,
                            engine,
                            empty,
                            PAD * scale,
                            (y + (ROW_H - sans.line_height) / 2.0) * scale,
                            &sans,
                            scale,
                            rgba(umber),
                        );
                    }
                    let mut slots = layout.rows.iter();
                    for network in networks {
                        let rect = (PAD, y, WIDTH - 2.0 * PAD, ROW_H);
                        let connectable = crate::wifi::connectable(network.security);
                        let ink = if connectable { theme.fg } else { theme.muted };
                        let label = if connectable {
                            network.ssid.clone()
                        } else {
                            format!("{} · not connectable", network.ssid)
                        };
                        draw_text(
                            pixmap,
                            engine,
                            &label,
                            rect.0 * scale,
                            (rect.1 + (ROW_H - sans.line_height) / 2.0) * scale,
                            &sans,
                            scale,
                            rgba(ink),
                        );
                        // Signal bars at the right edge, the lock mark
                        // for secured rows, the check for the connected one.
                        let bars_x = WIDTH - PAD - 8.0;
                        draw_signal_bars(
                            pixmap,
                            scale,
                            (bars_x, rect.1 + ROW_H / 2.0),
                            crate::wifi::signal_bars(network.strength),
                            rgba(ink),
                        );
                        let mark_x = bars_x - 34.0;
                        if network.connected {
                            stroke_polyline(
                                pixmap,
                                &[
                                    (mark_x * scale, (rect.1 + ROW_H / 2.0) * scale),
                                    ((mark_x + 3.0) * scale, (rect.1 + ROW_H / 2.0 + 3.0) * scale),
                                    ((mark_x + 8.0) * scale, (rect.1 + ROW_H / 2.0 - 4.0) * scale),
                                ],
                                1.8 * scale,
                                rgba(theme.accent),
                            );
                        } else if network.security != crate::wifi::Security::Open {
                            fill_rounded(
                                pixmap,
                                (mark_x - 1.0) * scale,
                                (rect.1 + ROW_H / 2.0) * scale,
                                8.0 * scale,
                                6.0 * scale,
                                1.5 * scale,
                                rgba(ink),
                            );
                            fill_rounded(
                                pixmap,
                                (mark_x + 2.0) * scale,
                                (rect.1 + ROW_H / 2.0 - 4.0) * scale,
                                2.0 * scale,
                                4.0 * scale,
                                1.0 * scale,
                                rgba(ink),
                            );
                        }
                        let _ = slots.next();
                        y += ROW_H;
                    }
                }
            }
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

/// One profile radio row (F18 T1, S3): the dot (ring when active, the
/// reference's radio button) and the profile's display name.
#[allow(clippy::too_many_arguments)]
fn draw_profile_row(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    sans: &TextSpec,
    scale: f32,
    theme: &crate::theme::Theme,
    pill: crate::theme::Rgba,
    accent_deep: crate::theme::Rgba,
    label: &str,
    selected: bool,
    rect: Rect,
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
    draw_text(pixmap, engine, label, text_x, text_y, sans, scale, rgba(theme.fg));
}

/// A profile row's display name: the daemon's machine names get the
/// reference's human wording; any future name stays honest — first
/// letter capitalized, nothing invented.
pub fn profile_label(name: &str) -> String {
    match name {
        "power-saver" => "Power saver".to_string(),
        "balanced" => "Balanced".to_string(),
        "performance" => "Performance".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// The text style every popout row shares.
fn row_spec<'a>(config: &'a BarConfig) -> TextSpec<'a> {
    TextSpec {
        family: &config.document.desktop.fonts.sans,
        size: 13.0,
        line_height: 13.0 * 1.45,
    }
}

/// The Wi-Fi radio switch glyph (F18 T2, S4): a rounded track with a
/// knob seated right when on, left when off.
fn draw_switch(
    pixmap: &mut tiny_skia::Pixmap,
    scale: f32,
    rect: (f32, f32, f32, f32),
    on: bool,
    pill: [u8; 4],
    accent: [u8; 4],
) {
    let (x, y, w, h) = rect;
    let ink = if on { accent } else { pill };
    fill_rounded(pixmap, x * scale, y * scale, w * scale, h * scale, (h / 2.0) * scale, ink);
    let knob = h - 4.0;
    let cx = if on { x + w - knob / 2.0 - 2.0 } else { x + knob / 2.0 + 2.0 };
    fill_circle(pixmap, cx * scale, (y + h / 2.0) * scale, (knob / 2.0) * scale, pill);
}

/// The signal-bars glyph: `bars` (1..=4) ascending bars from the
/// baseline dot; shorter stacks read as weaker signal.
fn draw_signal_bars(
    pixmap: &mut tiny_skia::Pixmap,
    scale: f32,
    base: (f32, f32),
    bars: usize,
    ink: [u8; 4],
) {
    let (x, cy) = base;
    fill_circle(pixmap, x * scale, cy * scale, 1.5 * scale, ink);
    for index in 0..3 {
        if index + 1 >= bars {
            break;
        }
        let height = 4.0 + index as f32 * 3.0;
        let bx = x - 10.0 + index as f32 * 5.0;
        fill_rounded(
            pixmap,
            bx * scale,
            (cy + 1.5 - height) * scale,
            3.0 * scale,
            height * scale,
            1.0 * scale,
            ink,
        );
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

    fn power_content(battery: bool, active: &str) -> Content {
        Content::Power {
            battery: battery.then_some(crate::power::BatteryState {
                percentage: 76.4,
                charging: crate::power::ChargeState::Charging,
            }),
            profiles: vec![
                "power-saver".to_string(),
                "balanced".to_string(),
                "performance".to_string(),
            ],
            active: Some(active.to_string()),
        }
    }

    fn wifi_page_list() -> Content {
        Content::Wifi {
            enabled: true,
            networks: vec![
                crate::wifi::NetworkEntry {
                    ssid: "casa".to_string(),
                    ssid_bytes: b"casa".to_vec(),
                    strength: 80,
                    security: crate::wifi::Security::Psk,
                    connected: true,
                    saved: true,
                    ap: "/ap/1".to_string(),
                    device: "/dev/3".to_string(),
                    saved_path: Some("/saved/1".to_string()),
                },
                crate::wifi::NetworkEntry {
                    ssid: "uni".to_string(),
                    ssid_bytes: b"uni".to_vec(),
                    strength: 60,
                    security: crate::wifi::Security::Unsupported,
                    connected: false,
                    saved: false,
                    ap: "/ap/2".to_string(),
                    device: "/dev/3".to_string(),
                    saved_path: None,
                },
                crate::wifi::NetworkEntry {
                    ssid: "free".to_string(),
                    ssid_bytes: b"free".to_vec(),
                    strength: 30,
                    security: crate::wifi::Security::Open,
                    connected: false,
                    saved: false,
                    ap: "/ap/3".to_string(),
                    device: "/dev/3".to_string(),
                    saved_path: None,
                },
            ],
            attempt: None,
            entry: None,
        }
    }

    #[test]
    fn the_wifi_page_lists_pressable_rows_and_skips_unsupported_ones() {
        // F18 T2 (S4): one press slot per connectable network; the
        // 802.1X row draws WITHOUT a slot — shown as not connectable
        // from the shell. page_size and layout agree exactly.
        let content = wifi_page_list();
        let layout = layout_popout(&content);
        assert_eq!(
            layout.rows.iter().map(|row| row.slot.clone()).collect::<Vec<_>>(),
            vec![
                Slot::WifiToggle,
                Slot::NetworkPress { ssid_bytes: b"casa".to_vec() },
                // uni (802.1X) intentionally absent.
                Slot::NetworkPress { ssid_bytes: b"free".to_vec() },
            ],
            "toggle + connectable rows only"
        );
        let (width, height) = page_size(&content);
        assert_eq!(width, WIDTH);
        assert_eq!(height, PAD + ROW_H + GAP + TITLE_H + 3.0 * ROW_H + PAD);
    }

    #[test]
    fn the_wifi_entry_view_replaces_the_list_with_submit_and_cancel() {
        // F18 T2 (S4): the password entry page: the SSID title over the
        // dots-only field (NO slot — display only) and the two rows.
        let mut content = wifi_page_list();
        if let Content::Wifi { entry, .. } = &mut content {
            *entry = Some(WifiEntryView {
                ssid: "casa".to_string(),
                mask: "•••".to_string(),
            });
        }
        let layout = layout_popout(&content);
        assert_eq!(
            layout.rows.iter().map(|row| row.slot.clone()).collect::<Vec<_>>(),
            vec![Slot::EntrySubmit, Slot::EntryCancel],
        );
        let (width, height) = page_size(&content);
        assert_eq!(width, WIDTH);
        assert_eq!(height, PAD + TITLE_H + GAP + ROW_H + GAP + 2.0 * ROW_H + PAD);
    }

    #[test]
    fn the_wifi_attempt_line_adds_its_height_and_the_empty_list_words() {
        // The attempt feedback rides between the toggle and the rows.
        let mut content = wifi_page_list();
        if let Content::Wifi { attempt, .. } = &mut content {
            *attempt = Some(crate::wifi::AttemptState {
                ssid: "casa".to_string(),
                phase: crate::wifi::AttemptPhase::Failed(crate::wifi::AttemptFailure::SecretsRejected),
            });
        }
        let (_, height) = page_size(&content);
        assert_eq!(height, PAD + ROW_H + GAP + TITLE_H + GAP + TITLE_H + 3.0 * ROW_H + PAD);
    }

    fn the_power_page_lists_the_battery_line_and_profile_radio_rows() {
        // F18 T1 (S2/S3): the battery line (percentage and state) over
        // the profile radio rows — one hit per profile, page-local like
        // every page's rows.
        let layout = layout_popout(&power_content(true, "balanced"));
        assert_eq!(layout.rows.len(), 3, "one row per profile");
        assert_eq!(
            layout.rows.iter().map(|row| row.slot.clone()).collect::<Vec<_>>(),
            vec![
                Slot::Profile { name: "power-saver".to_string() },
                Slot::Profile { name: "balanced".to_string() },
                Slot::Profile { name: "performance".to_string() },
            ],
            "daemon order, page-local slots"
        );
        assert!(layout.slider.is_none(), "no slider on the power page");
        let (width, height) = page_size(&power_content(true, "balanced"));
        assert_eq!(width, WIDTH);
        assert_eq!(
            height,
            PAD + TITLE_H + GAP + TITLE_H + 3.0 * ROW_H + PAD,
            "battery line + profiles title + three rows"
        );
        // No battery (the desktop machine's panel): the profiles title
        // starts the page, the battery line is gone.
        let (width, height) = page_size(&power_content(false, "balanced"));
        assert_eq!(width, WIDTH);
        assert_eq!(height, PAD + TITLE_H + 3.0 * ROW_H + PAD);
        let layout = layout_popout(&power_content(false, "balanced"));
        assert_eq!(layout.rows[0].rect.1, PAD + TITLE_H, "rows start at the title");

        // Battery present, profile service gone (S3's gate): the panel
        // shows the battery line ONLY — no "Power profile" heading over
        // zero rows.
        let content = Content::Power {
            battery: Some(crate::power::BatteryState {
                percentage: 76.4,
                charging: crate::power::ChargeState::Charging,
            }),
            profiles: Vec::new(),
            active: None,
        };
        let (width, height) = page_size(&content);
        assert_eq!(width, WIDTH);
        assert_eq!(height, PAD + TITLE_H + GAP + PAD, "battery line only, no heading");
        let layout = layout_popout(&content);
        assert!(
            layout.rows.is_empty(),
            "no profile rows without a service, got {:?}",
            layout.rows
        );

        // Neither source: an empty pad (the opener gate keeps this box
        // closed — the geometry just stays honest about it).
        let (width, height) = page_size(&Content::Power {
            battery: None,
            profiles: Vec::new(),
            active: None,
        });
        assert_eq!(height, 2.0 * PAD, "nothing measurable without either source");
    }

    #[test]
    fn profile_labels_prettify_daemon_names() {
        assert_eq!(profile_label("power-saver"), "Power saver");
        assert_eq!(profile_label("balanced"), "Balanced");
        assert_eq!(profile_label("performance"), "Performance");
        // An unknown future profile name stays honest: capitalized, no
        // invented wording.
        assert_eq!(profile_label("turbo-boost"), "Turbo-boost");
    }

    #[test]
    fn the_power_page_paints_its_rows_and_battery_line() {
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        let config = BarConfig::new(doc).expect("the preset resolves");
        let mut engine = TextEngine::new();
        let (width, height) = page_size(&power_content(true, "balanced"));
        let mut pixmap = tiny_skia::Pixmap::new(width as u32, height as u32).expect("page");
        let layout = paint_popout(&mut pixmap, &mut engine, &power_content(true, "balanced"), &config, 1.0);
        // The battery line and the profiles title draw dark ink.
        let ink_in = |y0: f32, y1: f32| {
            let mut count = 0u32;
            for y in y0 as u32..y1 as u32 {
                for x in 0..width as u32 {
                    if let Some(p) = pixmap.pixel(x, y) {
                        if p.demultiply().alpha() > 100 {
                            count += 1;
                        }
                    }
                }
            }
            count
        };
        assert!(ink_in(PAD, PAD + TITLE_H) > 10, "the battery line paints");
        assert!(ink_in(PAD + TITLE_H + GAP, PAD + TITLE_H + GAP + TITLE_H) > 10, "the title paints");
        // The active profile's row paints the radio mark; rows paint text.
        let row_ink = layout
            .rows
            .iter()
            .map(|row| ink_in(row.rect.1, row.rect.1 + row.rect.3))
            .collect::<Vec<_>>();
        assert!(row_ink.iter().all(|ink| *ink > 5), "every profile row paints, got {row_ink:?}");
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
