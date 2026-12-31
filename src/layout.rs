//! Module seam + pure layout engine (F1 T4, S4 + S5).
//!
//! A [`Module`] turns resolved theme values plus bar state into island
//! content (workspace chips or a text label). [`layout_bar`] walks the
//! [`Document`]'s ordered slots, asks each declared module for content, and
//! produces concrete [`IslandLayout`] geometry: a horizontally centered
//! cluster of 30px-tall pills in the bar strip, with absolute chip/text
//! rects.
//!
//! No Wayland types, no IO: text is measured through the [`TextMeasure`]
//! seam, so the whole engine is unit-testable with a deterministic metric.

use std::collections::BTreeMap;
use std::fmt;

use crate::audio::{AudioState, Device};
use crate::config::{Document, EvalError, ModuleKind, Value};
use crate::media;
use crate::render::rail::StatusSlot;
use crate::theme::{Rgba, Theme};

/// Default tray icon edge in logical pixels (`icon_size` module param).
pub const TRAY_ICON_SIZE: f32 = 18.0;
/// Gap between tray icon slots.
pub const TRAY_ICON_GAP: f32 = 6.0;
/// Horizontal padding inside the tray island (each side).
pub const TRAY_PADDING: f32 = 10.0;

/// A rectangle in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self { x, y, width, height }
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    fn translated(mut self, dx: f32, dy: f32) -> Self {
        self.x += dx;
        self.y += dy;
        self
    }
}

/// Text measurement seam. The renderer's font engine implements it in the
/// wired bar; tests use [`FixedMeasure`].
pub trait TextMeasure {
    fn measure(&mut self, text: &str, font_size: f32) -> f32;
}

/// Deterministic measurement for tests: every character advances by
/// `advance` pixels (the font size is ignored).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FixedMeasure {
    pub advance: f32,
}

impl FixedMeasure {
    pub const fn new(advance: f32) -> Self {
        Self { advance }
    }
}

impl TextMeasure for FixedMeasure {
    fn measure(&mut self, text: &str, _font_size: f32) -> f32 {
        text.chars().count() as f32 * self.advance
    }
}

/// One niri workspace, as pushed by the event stream.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceState {
    pub id: u32,
    /// Workspace name; when absent the index is the label.
    pub name: Option<String>,
    pub index: u32,
    pub focused: bool,
    /// Any window on this workspace requests attention (F7 S1).
    pub urgent: bool,
    pub output: String,
}

impl WorkspaceState {
    pub fn new(id: u32, index: u32, focused: bool, output: impl Into<String>) -> Self {
        Self { id, name: None, index, focused, urgent: false, output: output.into() }
    }

    /// Display label: the workspace name, or its index.
    pub fn label(&self) -> String {
        match &self.name {
            Some(name) if !name.is_empty() => name.clone(),
            _ => self.index.to_string(),
        }
    }
}

/// Live inputs the modules render from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BarState {
    pub workspaces: Vec<WorkspaceState>,
    /// Focused app_id; `None` (or empty) hides the app island.
    pub focused_app: Option<String>,
    /// The focused-app island resolved an icon (F7 S3): the layout
    /// reserves the icon slot before the text.
    pub focused_app_has_icon: bool,
    /// The focused window's title, as pushed by the event stream (F7:
    /// shown when `[module.focused_app] show_title` is on).
    pub focused_app_title: String,
    /// Notifications seen since the center was last open (F9 badge).
    pub notif_unseen: u32,
    /// The clock island's full text (for example "21:27  ·  vie 25 dic").
    pub clock_text: String,
    /// Tray item identities in display order; empty hides the tray island.
    pub tray: Vec<String>,
    /// F10 S4: live audio snapshot for the speaker + mic indicators;
    /// unavailable devices still draw (dimmed), they never hide.
    pub audio: AudioState,
    /// F18 T5 (S6): the laptop snapshots the audio module mirrors into
    /// classic-bar status icons. `None` = no icon (the pill's exact
    /// gates: no battery, no profile daemon, no NM/adapter, no BlueZ
    /// adapter — the rail's rules verbatim).
    pub wifi: Option<crate::wifi::WifiState>,
    pub bluetooth: Option<crate::bluetooth::BtState>,
    pub battery: Option<crate::power::BatteryState>,
    pub power_profiles: Option<crate::power::ProfilesState>,
    /// F11 S2: every tracked MPRIS player. Paused players are retained
    /// here for the control-center panel (T4); the media island displays
    /// only actively playing players and hides when none is.
    pub media: Vec<media::PlayerState>,
    /// When set, only workspaces on this output are shown.
    pub output: Option<String>,
}

impl BarState {
    fn visible_workspaces(&self) -> impl Iterator<Item = &WorkspaceState> {
        self.workspaces
            .iter()
            .filter(|ws| self.output.as_deref().is_none_or(|output| ws.output == output))
    }
}

/// Cross-module test fixture: an all-empty bar state (no workspaces, no
/// players, nothing focused). Module tests fill only the fields they
/// exercise, so a new BarState field cannot silently change their meaning.
#[cfg(test)]
pub(crate) fn test_bar_state() -> BarState {
    BarState {
        workspaces: Vec::new(),
        focused_app: None,
        focused_app_has_icon: false,
        focused_app_title: String::new(),
        notif_unseen: 0,
        clock_text: String::new(),
        tray: Vec::new(),
        audio: AudioState::default(),
        wifi: None,
        bluetooth: None,
        battery: None,
        power_profiles: None,
        media: Vec::new(),
        output: None,
    }
}

/// A drawable item inside an island. Rects are absolute in the finished
/// layout, and relative to the island's content origin while a module builds
/// them.
#[derive(Clone, Debug, PartialEq)]
pub enum IslandItem {
    Chip {
        rect: Rect,
        label: String,
        focused: bool,
        /// Urgency dot under the label (F7 S1).
        urgent: bool,
        /// `None` when the chip has no background (unfocused).
        bg: Option<Rgba>,
        fg: Rgba,
    },
    Text {
        rect: Rect,
        text: String,
        color: Rgba,
    },
    /// F9: the notification-center bell chip (click opens the center;
    /// the renderer draws the unseen badge from the bar model).
    Bell { rect: Rect },
    /// F10: one audio indicator chip (speaker or mic); the renderer draws
    /// the live glyph from the bar model's audio snapshot.
    Audio { rect: Rect, device: Device },
    /// F11 T4: one media-island text item. Its own kind so the renderer
    /// can hand the bar a per-item click rect (opens the control center):
    /// modules can share an island, and a shared island's other items
    /// (clock, workspaces) must never inherit the media click.
    Media {
        rect: Rect,
        text: String,
        color: Rgba,
    },
    /// F18 T5 (S6): one laptop status icon (Wi-Fi, Bluetooth, battery,
    /// power profile). The renderer draws the live glyph from the bar
    /// model's snapshot — the same drawing code the rail's pill uses —
    /// and the bar routes the click to the matching panel. Only the
    /// state's existence places the item (the gates), never the config:
    /// an existing config.toml gains the icons without an edit.
    Status { rect: Rect, slot: StatusSlot },
    /// One tray icon slot. `key` identifies the SNI item so the renderer can
    /// resolve its icon and the bar can route clicks back to it.
    Icon {
        rect: Rect,
        key: String,
    },
}

impl IslandItem {
    fn translated(&self, dx: f32, dy: f32) -> Self {
        match self.clone() {
            Self::Chip { rect, label, focused, urgent, bg, fg } => Self::Chip {
                rect: rect.translated(dx, dy),
                label,
                focused,
                urgent,
                bg,
                fg,
            },
            Self::Bell { rect } => Self::Bell {
                rect: rect.translated(dx, dy),
            },
            Self::Status { rect, slot } => Self::Status {
                rect: rect.translated(dx, dy),
                slot,
            },
            Self::Audio { rect, device } => Self::Audio {
                rect: rect.translated(dx, dy),
                device,
            },
            Self::Media { rect, text, color } => Self::Media {
                rect: rect.translated(dx, dy),
                text,
                color,
            },
            Self::Text { rect, text, color } => Self::Text {
                rect: rect.translated(dx, dy),
                text,
                color,
            },
            Self::Icon { rect, key } => Self::Icon {
                rect: rect.translated(dx, dy),
                key,
            },
        }
    }
}

/// What one module contributes to a slot: total width (padding included)
/// and items relative to the slot's content origin.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleContent {
    pub width: f32,
    pub items: Vec<IslandItem>,
}

/// The module seam: declared in TOML, implemented by the bar's built-ins.
pub trait Module {
    fn id(&self) -> &str;
    fn kind(&self) -> ModuleKind;

    /// Island content for this frame, or `None` when the module hides.
    /// `available` is the width this module may occupy in the strip: the
    /// full bar width on the first pass, the exact leftover on the overflow
    /// refit pass (F11: only the media module fits itself to it — every
    /// other module's content is width-independent, so their layout never
    /// changes).
    fn content(
        &self,
        state: &BarState,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
        available: f32,
    ) -> Option<ModuleContent>;
}

/// Workspaces: one chip per visible workspace, the focused one accented.
#[derive(Clone, Debug)]
pub struct WorkspacesModule {
    id: String,
}

impl WorkspacesModule {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl Module for WorkspacesModule {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ModuleKind {
        ModuleKind::Workspaces
    }

    fn content(
        &self,
        state: &BarState,
        theme: &Theme,
        _measure: &mut dyn TextMeasure,
        _available: f32,
    ) -> Option<ModuleContent> {
        let visible: Vec<&WorkspaceState> = state.visible_workspaces().collect();
        let count = visible.len();
        let row_width = if count == 0 {
            0.0
        } else {
            count as f32 * theme.chip.width + (count - 1) as f32 * theme.chip.gap
        };
        let chip_y = (theme.island.height - theme.chip.height) / 2.0;
        let items = visible
            .iter()
            .enumerate()
            .map(|(index, ws)| {
                let x = theme.island.ws_padding
                    + index as f32 * (theme.chip.width + theme.chip.gap);
                let focused = ws.focused;
                IslandItem::Chip {
                    rect: Rect::new(x, chip_y, theme.chip.width, theme.chip.height),
                    label: ws.label(),
                    focused,
                    urgent: ws.urgent,
                    bg: focused.then_some(theme.accent),
                    fg: if focused { theme.bg } else { theme.fg },
                }
            })
            .collect();
        Some(ModuleContent { width: row_width + theme.island.ws_padding * 2.0, items })
    }
}

/// Clock: one text island.
#[derive(Clone, Debug)]
pub struct ClockModule {
    id: String,
}

impl ClockModule {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl Module for ClockModule {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ModuleKind {
        ModuleKind::Clock
    }

    fn content(
        &self,
        state: &BarState,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
        _available: f32,
    ) -> Option<ModuleContent> {
        let text = state.clock_text.clone();
        let text_width = measure.measure(&text, theme.text.size);
        let y = (theme.island.height - theme.text.line_height) / 2.0;
        Some(ModuleContent {
            width: text_width + theme.island.text_padding * 2.0,
            items: vec![IslandItem::Text {
                rect: Rect::new(theme.island.text_padding, y, text_width, theme.text.line_height),
                text,
                color: theme.fg,
            }],
        })
    }
}

/// Focused app: one text island, hidden when there is no focused window.
/// F9: the notification-center bell — one 16px chip; click opens the
/// center (routed in main), the badge is drawn from `BarState`.
#[derive(Clone, Debug)]
pub struct NotificationsModule {
    id: String,
}

impl NotificationsModule {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl Module for NotificationsModule {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ModuleKind {
        ModuleKind::Notifications
    }

    fn content(
        &self,
        _state: &BarState,
        theme: &Theme,
        _measure: &mut dyn TextMeasure,
        _available: f32,
    ) -> Option<ModuleContent> {
        let width = APP_ICON_DRAW + theme.island.text_padding * 2.0;
        Some(ModuleContent {
            width,
            items: vec![IslandItem::Bell {
                rect: Rect::new(
                    theme.island.text_padding,
                    (theme.island.height - APP_ICON_DRAW) / 2.0,
                    APP_ICON_DRAW,
                    APP_ICON_DRAW,
                ),
            }],
        })
    }
}

/// F10 S4: the control-center audio indicators — speaker + mic chips,
/// always visible while the module is in a slot (even unavailable, the
/// renderer draws the glyph dimmed). The live state comes from
/// `BarState::audio`; the click that opens the panel lands in slice B.
#[derive(Clone, Debug)]
pub struct AudioModule {
    id: String,
}

impl AudioModule {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl Module for AudioModule {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ModuleKind {
        ModuleKind::Audio
    }

    fn content(
        &self,
        state: &BarState,
        theme: &Theme,
        _measure: &mut dyn TextMeasure,
        _available: f32,
    ) -> Option<ModuleContent> {
        // S4: both indicators are always visible — the live state only
        // changes what the glyphs draw (unavailable renders dimmed), so
        // the module never hides its slot.
        let y = (theme.island.height - APP_ICON_DRAW) / 2.0;
        let mut items = vec![
            IslandItem::Audio {
                rect: Rect::new(theme.island.text_padding, y, APP_ICON_DRAW, APP_ICON_DRAW),
                device: Device::Output,
            },
            IslandItem::Audio {
                rect: Rect::new(
                    theme.island.text_padding + APP_ICON_DRAW + AUDIO_ICON_GAP,
                    y,
                    APP_ICON_DRAW,
                    APP_ICON_DRAW,
                ),
                device: Device::Mic,
            },
        ];
        // F18 T5 (S6): the laptop status icons ride the audio module in
        // the pill's exact order (speaker, mic, Wi-Fi, Bluetooth,
        // battery, power profile) and under its exact gates: only a
        // present state places its icon, so the module never grows for
        // a machine that lacks one. This is why an existing config.toml
        // needs no edit and keeps its module order: the icons are the
        // audio module's own content, not a new slot.
        let mut next_x =
            theme.island.text_padding + 2.0 * (APP_ICON_DRAW + AUDIO_ICON_GAP);
        for (slot, present) in [
            (StatusSlot::Wifi, state.wifi.is_some()),
            (StatusSlot::Bluetooth, state.bluetooth.is_some()),
            (StatusSlot::Battery, state.battery.is_some()),
            (StatusSlot::PowerProfile, state.power_profiles.is_some()),
        ] {
            if present {
                items.push(IslandItem::Status {
                    rect: Rect::new(next_x, y, APP_ICON_DRAW, APP_ICON_DRAW),
                    slot,
                });
                next_x += APP_ICON_DRAW + AUDIO_ICON_GAP;
            }
        }
        let width =
            next_x - AUDIO_ICON_GAP + theme.island.text_padding;
        Some(ModuleContent { width, items })
    }
}

/// F7 S3: app icon slot inside the focused-app island (layout geometry +
/// the renderer draw at the same coordinates).
pub const APP_ICON_DRAW: f32 = 16.0;
pub const APP_ICON_GAP: f32 = 6.0;
pub const APP_ICON_PAD: f32 = 8.0;

/// F10: gap between the speaker and mic chips inside the audio island.
pub const AUDIO_ICON_GAP: f32 = 6.0;

#[derive(Clone, Debug)]
pub struct FocusedAppModule {
    id: String,
    hide_empty: bool,
    /// Always show the focused window's title (the "page name") instead
    /// of icon-only. Default off (F7 user request).
    show_title: bool,
}

impl FocusedAppModule {
    pub fn new(id: impl Into<String>, hide_empty: bool, show_title: bool) -> Self {
        Self { id: id.into(), hide_empty, show_title }
    }
}

impl Module for FocusedAppModule {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ModuleKind {
        ModuleKind::FocusedApp
    }

    fn content(
        &self,
        state: &BarState,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
        _available: f32,
    ) -> Option<ModuleContent> {
        let app = state.focused_app.clone().unwrap_or_default();
        if app.is_empty() && self.hide_empty {
            return None;
        }
        // F7: icon-only by default; show_title swaps in the page title
        // (app name as fallback) until the window closes.
        let text = if self.show_title {
            if state.focused_app_title.is_empty() { app } else { truncate_title(&state.focused_app_title, FOCUSED_APP_TITLE_MAX) }
        } else {
            String::new()
        };
        let has_text = !text.is_empty();
        let text_width = if has_text { measure.measure(&text, theme.text.size) } else { 0.0 };
        // The gap only exists between icon and text; icon-only pills are
        // symmetric (16 + 2×padding).
        let icon_w = if state.focused_app_has_icon {
            APP_ICON_DRAW + if has_text { APP_ICON_GAP } else { 0.0 }
        } else {
            0.0
        };
        let y = (theme.island.height - theme.text.line_height) / 2.0;
        let mut items = Vec::new();
        if !text.is_empty() {
            items.push(IslandItem::Text {
                rect: Rect::new(
                    theme.island.text_padding + icon_w,
                    y,
                    text_width,
                    theme.text.line_height,
                ),
                text,
                color: theme.fg,
            });
        }
        Some(ModuleContent {
            width: icon_w + text_width + theme.island.text_padding * 2.0,
            items,
        })
    }
}

/// Long titles collapse with an ellipsis so the island never floods the bar.
/// Text of one island line, bounded to `max_chars` with an ellipsis when
/// longer (chars-safe: multi-byte titles truncate on char boundaries).
/// Shared by the focused-app title and the F11 media island so both keep
/// the same long-text invariant.
pub(crate) fn truncate_title(title: &str, max_chars: usize) -> String {
    if title.chars().count() <= max_chars {
        title.to_string()
    } else {
        let cut: String = title.chars().take(max_chars - 1).collect();
        format!("{cut}…")
    }
}

/// Title display ceiling (F7 S3), in characters.
const FOCUSED_APP_TITLE_MAX: usize = 40;

/// Tray: one square icon slot per SNI item, hidden when the tray is empty.
#[derive(Clone, Debug)]
pub struct TrayModule {
    id: String,
    icon_size: f32,
}

impl TrayModule {
    pub fn new(id: impl Into<String>, icon_size: f32) -> Self {
        Self { id: id.into(), icon_size }
    }
}

impl Module for TrayModule {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ModuleKind {
        ModuleKind::Tray
    }

    fn content(
        &self,
        state: &BarState,
        theme: &Theme,
        _measure: &mut dyn TextMeasure,
        _available: f32,
    ) -> Option<ModuleContent> {
        let count = state.tray.len();
        if count == 0 {
            return None;
        }
        let size = self.icon_size;
        let y = (theme.island.height - size) / 2.0;
        let items = state
            .tray
            .iter()
            .enumerate()
            .map(|(index, key)| IslandItem::Icon {
                rect: Rect::new(
                    TRAY_PADDING + index as f32 * (size + TRAY_ICON_GAP),
                    y,
                    size,
                    size,
                ),
                key: key.clone(),
            })
            .collect();
        Some(ModuleContent {
            width: count as f32 * size
                + count.saturating_sub(1) as f32 * TRAY_ICON_GAP
                + TRAY_PADDING * 2.0,
            items,
        })
    }
}

/// The modules declared by a document, keyed by id.
#[derive(Default)]
pub struct ModuleSet {
    modules: BTreeMap<String, Box<dyn Module>>,
}

impl ModuleSet {
    /// Instantiates every `[module.<id>]` declaration. Module parameters are
    /// evaluated here, so a bad parameter is an error instead of a silent
    /// default.
    pub fn from_document(doc: &Document) -> Result<Self, LayoutError> {
        let ctx = doc.eval_context().map_err(LayoutError::Eval)?;
        let mut modules: BTreeMap<String, Box<dyn Module>> = BTreeMap::new();
        for decl in doc.modules.values() {
            let module: Box<dyn Module> = match decl.kind {
                ModuleKind::Workspaces => Box::new(WorkspacesModule::new(decl.id.clone())),
                ModuleKind::Notifications => {
                    Box::new(NotificationsModule::new(decl.id.clone()))
                }
                ModuleKind::Audio => Box::new(AudioModule::new(decl.id.clone())),
                ModuleKind::Media => Box::new(crate::media_ui::MediaModule::new(decl.id.clone())),
                ModuleKind::Clock => Box::new(ClockModule::new(decl.id.clone())),
                ModuleKind::FocusedApp => {
                    let hide_empty = match decl
                        .param(&ctx, "hide_empty")
                        .map_err(LayoutError::Eval)?
                    {
                        Some(Value::Bool(flag)) => flag,
                        Some(other) => {
                            return Err(LayoutError::ParamType {
                                module: decl.id.clone(),
                                param: "hide_empty".to_string(),
                                expected: "bool",
                                found: other.type_name(),
                            });
                        }
                        None => true,
                    };
                    let show_title = match decl
                        .param(&ctx, "show_title")
                        .map_err(LayoutError::Eval)?
                    {
                        Some(Value::Bool(flag)) => flag,
                        Some(other) => {
                            return Err(LayoutError::ParamType {
                                module: decl.id.clone(),
                                param: "show_title".to_string(),
                                expected: "bool",
                                found: other.type_name(),
                            });
                        }
                        None => false,
                    };
                    Box::new(FocusedAppModule::new(decl.id.clone(), hide_empty, show_title))
                }
                ModuleKind::Tray => {
                    let icon_size = match decl.param(&ctx, "icon_size").map_err(LayoutError::Eval)? {
                        Some(Value::Num(number)) if number.is_finite() && number >= 0.0 => {
                            number as f32
                        }
                        Some(Value::Num(number)) => {
                            return Err(LayoutError::InvalidParam {
                                module: decl.id.clone(),
                                param: "icon_size".to_string(),
                                problem: format!(
                                    "must be a non-negative number, found {number}"
                                ),
                            });
                        }
                        Some(other) => {
                            return Err(LayoutError::ParamType {
                                module: decl.id.clone(),
                                param: "icon_size".to_string(),
                                expected: "number",
                                found: other.type_name(),
                            });
                        }
                        None => TRAY_ICON_SIZE,
                    };
                    Box::new(TrayModule::new(decl.id.clone(), icon_size))
                }
            };
            modules.insert(decl.id.clone(), module);
        }
        Ok(Self { modules })
    }

    pub fn get(&self, id: &str) -> Option<&dyn Module> {
        self.modules.get(id).map(|module| module.as_ref())
    }

    pub fn len(&self) -> usize {
        self.modules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }
}

/// One finished island pill with absolute geometry and drawable items.
#[derive(Clone, Debug, PartialEq)]
pub struct IslandLayout {
    /// Index of the `[[slot]]` that produced it.
    pub slot: usize,
    /// Module ids that contributed content, in slot order.
    pub modules: Vec<String>,
    /// Each contributing module's own region inside the island, in slot
    /// order (absolute rect). Module-local geometry lets the renderer
    /// place per-module art — the focused-app icon — without overlaying
    /// island-mates like the audio chips.
    pub module_rects: Vec<(String, Rect)>,
    pub rect: Rect,
    pub radius: f32,
    pub bg: Rgba,
    pub border: Rgba,
    pub items: Vec<IslandItem>,
}

/// Lays out the bar: `(Document, theme, state) → islands`.
///
/// Slots are visited in declaration order. A slot whose modules all hide is
/// dropped (so a missing focused app removes the middle island), and the
/// remaining islands are centered as one cluster in `bar_width`, separated by
/// `[bar].gap`.
pub fn layout_bar(
    doc: &Document,
    theme: &Theme,
    state: &BarState,
    bar_width: f32,
    measure: &mut dyn TextMeasure,
) -> Result<Vec<IslandLayout>, LayoutError> {
    let modules = ModuleSet::from_document(doc)?;
    layout_with_modules(doc, theme, state, bar_width, measure, &modules)
}

fn layout_with_modules(
    doc: &Document,
    theme: &Theme,
    state: &BarState,
    bar_width: f32,
    measure: &mut dyn TextMeasure,
    modules: &ModuleSet,
) -> Result<Vec<IslandLayout>, LayoutError> {
    // Gather content first: widths are needed to center the whole cluster.
    // First pass: every module may use the whole strip width.
    let mut pending: Vec<(usize, Vec<String>, Vec<ModuleContent>)> =
        gather_contents(doc, state, theme, measure, modules, bar_width);

    let gap = theme.bar_gap as f32;
    // F11 BLOCK (review): the media island is the only width-unbounded one
    // (track text). When the cluster overflows the strip, re-ask ONLY the
    // media modules with the exact width the other islands leave over; if
    // even the refit cannot fit, media omits itself entirely and every
    // other island keeps its contents byte-identical.
    if cluster_width(&pending, gap) > bar_width {
        refit_media_islands(&mut pending, state, theme, measure, modules, bar_width, gap);
    }

    let total = cluster_width(&pending, gap);
    let mut x = ((bar_width - total) / 2.0).max(0.0);

    let mut islands = Vec::with_capacity(pending.len());
    for (slot, ids, contents) in pending {
        let width: f32 = contents.iter().map(|content| content.width).sum();
        let mut items = Vec::new();
        let mut module_rects = Vec::with_capacity(ids.len());
        let mut offset = 0.0;
        for (id, content) in ids.iter().zip(&contents) {
            // Module-local region: the island-relative rect this module's
            // own content occupies, recorded before the offset advances.
            module_rects.push((
                id.clone(),
                Rect::new(x + offset, theme.island.y, content.width, theme.island.height),
            ));
            items.extend(
                content
                    .items
                    .iter()
                    .map(|item| item.translated(x + offset, theme.island.y)),
            );
            offset += content.width;
        }
        islands.push(IslandLayout {
            slot,
            modules: ids,
            module_rects,
            rect: Rect::new(x, theme.island.y, width, theme.island.height),
            radius: theme.island.radius,
            bg: theme.bg,
            border: theme.hover,
            items,
        });
        x += width + gap;
    }
    Ok(islands)
}

/// First layout pass: every module's content at the full `available` width.
fn gather_contents(
    doc: &Document,
    state: &BarState,
    theme: &Theme,
    measure: &mut dyn TextMeasure,
    modules: &ModuleSet,
    available: f32,
) -> Vec<(usize, Vec<String>, Vec<ModuleContent>)> {
    let mut pending: Vec<(usize, Vec<String>, Vec<ModuleContent>)> = Vec::new();
    for (slot_index, slot) in doc.slots.iter().enumerate() {
        let mut ids = Vec::new();
        let mut contents = Vec::new();
        for id in &slot.modules {
            let Some(module) = modules.get(id) else {
                continue;
            };
            if let Some(content) = module.content(state, theme, measure, available) {
                ids.push(id.clone());
                contents.push(content);
            }
        }
        if !contents.is_empty() {
            pending.push((slot_index, ids, contents));
        }
    }
    pending
}

/// Width of the whole island cluster, gaps included.
fn cluster_width(
    pending: &[(usize, Vec<String>, Vec<ModuleContent>)],
    gap: f32,
) -> f32 {
    pending
        .iter()
        .map(|(_, _, contents)| contents.iter().map(|content| content.width).sum::<f32>())
        .sum::<f32>()
        + gap * pending.len().saturating_sub(1) as f32
}

/// Overflow refit (F11): the media island is the only one whose width grows
/// with content (track text). Re-ask ONLY the media modules — each with the
/// exact width left over by everything else, split evenly if several are
/// slotted — and drop any that still cannot fit. Nonmedia contents are
/// never re-computed, so their layout (and the controls inside them) stays
/// byte-identical; when nonmedia alone overflows a degenerate strip, media
/// simply omits and the nonmedia baseline is preserved as-is.
fn refit_media_islands(
    pending: &mut Vec<(usize, Vec<String>, Vec<ModuleContent>)>,
    state: &BarState,
    theme: &Theme,
    measure: &mut dyn TextMeasure,
    modules: &ModuleSet,
    bar_width: f32,
    gap: f32,
) {
    let is_media = |id: &str| modules.get(id).is_some_and(|m| m.kind() == ModuleKind::Media);
    let media_islands = pending
        .iter()
        .filter(|(_, ids, _)| ids.iter().any(|id| is_media(id)))
        .count();
    if media_islands == 0 {
        return; // overflow without media: not ours to fix
    }
    // BLOCK (review): the budget subtracts ONLY the pure nonmedia islands'
    // widths. A mixed island's nonmedia width is subtracted exactly once —
    // inside its own per-island budget below — never twice.
    let nonmedia_total: f32 = pending
        .iter()
        .filter(|(_, ids, _)| !ids.iter().any(|id| is_media(id)))
        .map(|(_, _, contents)| contents.iter().map(|content| content.width).sum::<f32>())
        .sum();
    let gaps = gap * pending.len().saturating_sub(1) as f32;
    // Each media island gets an equal share of what the strip has left;
    // with the real single media slot it is everything the others spare.
    let media_budget = ((bar_width - nonmedia_total - gaps) / media_islands as f32).max(0.0);

    for (_slot, ids, contents) in pending.iter_mut() {
        if !ids.iter().any(|id| is_media(id)) {
            continue;
        }
        let old_ids = ids.clone();
        let old_contents = std::mem::take(contents);
        let nonmedia_in_island: f32 = old_ids
            .iter()
            .zip(&old_contents)
            .filter(|(id, _)| !is_media(id))
            .map(|(_, content)| content.width)
            .sum();
        let module_available = media_budget - nonmedia_in_island;
        // The once for this island's nonmedia width happens right here: the
        // media module may use the budget minus exactly its own island's
        // nonmedia content, so island ≤ media_budget holds and the strip
        // total fits exactly.
        let mut new_ids = Vec::with_capacity(old_ids.len());
        let mut new_contents = Vec::with_capacity(old_contents.len());
        for (id, stored) in old_ids.iter().zip(&old_contents) {
            let content = if is_media(id) {
                // Re-asked with the exact leftover width; the module omits
                // itself when even the ellipsis cannot fit.
                modules
                    .get(id)
                    .and_then(|module| module.content(state, theme, measure, module_available))
            } else {
                // Nonmedia content is reused verbatim, never recomputed:
                // their layout and controls cannot move a pixel.
                Some(stored.clone())
            };
            if let Some(content) = content {
                new_ids.push(id.clone());
                new_contents.push(content);
            }
        }
        *ids = new_ids;
        *contents = new_contents;
    }

    // Drop islands that emptied (media omitted inside them), then — if the
    // cluster STILL overflows (degenerate strip) — drop media entirely so
    // the nonmedia baseline stands.
    pending.retain(|(_, ids, contents)| !contents.is_empty() && !ids.is_empty());
    if cluster_width(pending, gap) > bar_width {
        for (_, ids, contents) in pending.iter_mut() {
            while let Some(index) = ids.iter().position(|id| is_media(id)) {
                ids.remove(index);
                contents.remove(index);
            }
        }
        pending.retain(|(_, ids, contents)| !contents.is_empty() && !ids.is_empty());
    }
}

/// A layout could not be built.
#[derive(Clone, Debug, PartialEq)]
pub enum LayoutError {
    Eval(EvalError),
    ParamType {
        module: String,
        param: String,
        expected: &'static str,
        found: &'static str,
    },
    InvalidParam {
        module: String,
        param: String,
        problem: String,
    },
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Eval(err) => write!(f, "module evaluation failed: {err}"),
            Self::ParamType { module, param, expected, found } => {
                write!(f, "module `{module}`: `{param}` must be a {expected}, found {found}")
            }
            Self::InvalidParam { module, param, problem } => {
                write!(f, "module `{module}`: `{param}` {problem}")
            }
        }
    }
}

impl std::error::Error for LayoutError {}

impl From<EvalError> for LayoutError {
    fn from(err: EvalError) -> Self {
        Self::Eval(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio;
    use crate::theme::{default_document, default_theme};

    const BAR_WIDTH: f32 = 1440.0;

    fn measure() -> FixedMeasure {
        FixedMeasure::new(7.0)
    }

    fn state() -> BarState {
        BarState {
            wifi: None,
            bluetooth: None,
            battery: None,
            power_profiles: None,
            workspaces: vec![
                WorkspaceState::new(1, 1, true, "DP-2"),
                WorkspaceState::new(2, 2, false, "DP-2"),
            ],
            focused_app: Some("Firefox".into()),
            focused_app_has_icon: false,
            focused_app_title: String::new(),
            notif_unseen: 0,
            clock_text: "21:27  ·  vie 25 dic".into(),
            tray: Vec::new(),
            audio: audio::AudioState {
                output: audio::DeviceState {
                    volume: Some(0.75),
                    muted: false,
                    available: true,
                    ..Default::default()
                },
                mic: audio::DeviceState {
                    volume: Some(0.6),
                    muted: true,
                    available: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            media: Vec::new(),
            output: None,
        }
    }

    fn layout(state: &BarState) -> Vec<IslandLayout> {
        let doc = default_document().expect("default document");
        let theme = default_theme().expect("default theme");
        layout_bar(&doc, &theme, state, BAR_WIDTH, &mut measure()).expect("layout")
    }

    fn ids(islands: &[IslandLayout]) -> Vec<String> {
        islands
            .iter()
            .map(|island| island.modules.join(","))
            .collect()
    }

    #[test]
    fn default_config_lays_out_islands_in_slot_order() {
        let islands = layout(&state());
        // F9: the bell joined the tray slot; F10: the audio chips follow,
        // so the right island never drops (bell and audio always render).
        // F11: the media slot sits between the focused app and the clock;
        // with no player playing it drops ENTIRELY (S2), so its slot
        // index is skipped by the surviving islands.
        assert_eq!(islands.len(), 4);
        assert_eq!(
            ids(&islands),
            vec![
                "workspaces",
                "focused_app",
                "clock",
                "notifications,audio"
            ]
        );
        assert_eq!(islands.iter().map(|island| island.slot).collect::<Vec<_>>(), vec![0, 1, 3, 4]);
    }

    #[test]
    fn focused_app_island_reserves_the_icon_slot() {
        let base = layout(&state())
            .into_iter()
            .find(|i| i.modules.iter().any(|m| m == "focused_app"))
            .expect("app island");
        let mut s = state();
        s.focused_app_has_icon = true;
        let island = layout(&s)
            .into_iter()
            .find(|i| i.modules.iter().any(|m| m == "focused_app"))
            .expect("app island");
        // F7 icon-only: no ghost gap — width = 16 + 2×padding, and the
        // icon is CENTERED in the pill (no text slot).
        assert_eq!(island.rect.width, base.rect.width + APP_ICON_DRAW);
        // Icon-only by default: no text items in either island.
        assert!(island.items.is_empty() && base.items.is_empty());
    }

    #[test]
    fn islands_use_the_current_bar_geometry() {
        let theme = default_theme().expect("default theme");
        let islands = layout(&state());

        for island in &islands {
            assert_eq!(island.rect.y, 5.0);
            assert_eq!(island.rect.height, 30.0);
            assert_eq!(island.radius, 15.0);
            assert_eq!(island.bg, theme.bg);
            assert_eq!(island.border, theme.hover);
        }

        // Centered cluster, left to right with the bar gap.
        let first = islands.first().expect("first").rect;
        let last = islands.last().expect("last").rect;
        assert!((first.x - (BAR_WIDTH - last.right())).abs() < 1e-4, "cluster not centered");
        for pair in islands.windows(2) {
            assert_eq!(pair[1].rect.x, pair[0].rect.right() + 10.0);
        }
    }

    #[test]
    fn island_widths_match_the_formulas() {
        let theme = default_theme().expect("default theme");
        let state = state();
        let islands = layout(&state);

        // workspaces: chips (26 each + 4 gap) + 10 padding each side.
        assert_eq!(islands[0].rect.width, 2.0 * 26.0 + 4.0 + 20.0);

        // text islands: F7 default is icon-only for focused_app (28 =
        // padding only); the clock keeps text + 14 padding each side.
        assert_eq!(islands[1].rect.width, 28.0);
        let clock_width = state.clock_text.chars().count() as f32 * 7.0;
        assert_eq!(islands[2].rect.width, clock_width + 28.0);
        assert_eq!(theme.island.text_padding * 2.0, 28.0);
    }

    #[test]
    fn workspace_chips_are_26x20_and_laid_out_inside_the_pill() {
        let islands = layout(&state());
        let island = &islands[0];
        let chips: Vec<&IslandItem> = island
            .items
            .iter()
            .filter(|item| matches!(item, IslandItem::Chip { .. }))
            .collect();
        assert_eq!(chips.len(), 2);

        let IslandItem::Chip { rect, label, focused, urgent, bg, fg } = chips[0] else {
            unreachable!()
        };
        assert_eq!(*rect, Rect::new(island.rect.x + 10.0, 10.0, 26.0, 20.0));
        assert_eq!(label, "1");
        assert!(*focused);
        assert!(!*urgent);
        assert_eq!(*bg, Some(Rgba::rgb(0x7a, 0xa2, 0xf7)));
        assert_eq!(*fg, Rgba::rgb(0x1a, 0x1b, 0x26));

        let IslandItem::Chip { rect, focused, bg, .. } = chips[1] else {
            unreachable!()
        };
        assert_eq!(rect.x, island.rect.x + 10.0 + 26.0 + 4.0);
        assert!(!*focused);
        assert_eq!(*bg, None);
    }

    #[test]
    fn text_items_start_after_the_text_padding() {
        // F7: the focused_app island is ICON-ONLY by default (show_title
        // off) — the clock island carries the text-position invariant now.
        let islands = layout(&state());
        assert!(islands[1].items.is_empty(), "icon-only app island has no text");
        let IslandItem::Text { rect, text, .. } = &islands[2].items[0] else {
            panic!("expected clock text");
        };
        assert_eq!(text, "21:27  ·  vie 25 dic");
        assert_eq!(rect.x, islands[2].rect.x + 14.0);
        assert_eq!(rect.y, 5.0 + (30.0 - 16.0) / 2.0);
    }

    #[test]
    fn audio_module_renders_the_speaker_and_mic_chips() {
        let islands = layout(&state());
        let island = islands
            .iter()
            .find(|i| i.modules.iter().any(|m| m == "audio"))
            .expect("audio island");
        let mut chips = island.items.iter().filter_map(|item| match item {
            IslandItem::Audio { rect, device } => Some((*device, *rect)),
            _ => None,
        });
        let Some((Device::Output, speaker)) = chips.next() else {
            panic!("expected the speaker chip");
        };
        let Some((Device::Mic, mic)) = chips.next() else {
            panic!("expected the mic chip");
        };
        assert!(chips.next().is_none(), "exactly two audio chips");
        assert_eq!((speaker.width, speaker.height), (APP_ICON_DRAW, APP_ICON_DRAW));
        assert_eq!((mic.width, mic.height), (APP_ICON_DRAW, APP_ICON_DRAW));
        assert_eq!(mic.x, speaker.x + APP_ICON_DRAW + AUDIO_ICON_GAP);
        assert_eq!(mic.y, speaker.y);
        let theme = default_theme().expect("theme");
        // Three chips (bell + speaker + mic), one gap, four paddings.
        assert_eq!(
            island.rect.width,
            APP_ICON_DRAW * 3.0 + AUDIO_ICON_GAP + theme.island.text_padding * 4.0
        );
    }

    #[test]
    fn audio_module_carries_the_laptop_status_icons_behind_their_gates() {
        // F18 T5 (S6): the classic bar's audio module mirrors the rail
        // pill's status slots — same order, same gates. No state, no
        // icons: the two-chip island keeps its exact width.
        let islands = layout(&state());
        let island = islands
            .iter()
            .find(|i| i.modules.iter().any(|m| m == "audio"))
            .expect("audio island");
        assert!(
            island.items.iter().all(|item| !matches!(item, IslandItem::Status { .. })),
            "no status icon without state"
        );

        // A full laptop: every icon rides, in the pill's exact order
        // (speaker, mic, Wi-Fi, Bluetooth, battery, power profile).
        let mut s = state();
        s.wifi = Some(crate::wifi::WifiState { enabled: true, networks: Vec::new() });
        s.bluetooth = Some(crate::bluetooth::BtState {
            powered: true,
            discovering: false,
            devices: Vec::new(),
        });
        s.battery = Some(crate::power::BatteryState {
            percentage: 88.0,
            charging: crate::power::ChargeState::Discharging,
        });
        s.power_profiles = Some(crate::power::ProfilesState {
            available: vec!["balanced".into()],
            active: "balanced".into(),
        });
        let islands = layout(&s);
        let island = islands
            .iter()
            .find(|i| i.modules.iter().any(|m| m == "audio"))
            .expect("audio island");
        let slots: Vec<StatusSlot> = island
            .items
            .iter()
            .filter_map(|item| match item {
                IslandItem::Status { slot, .. } => Some(*slot),
                _ => None,
            })
            .collect();
        assert_eq!(
            slots,
            vec![
                StatusSlot::Wifi,
                StatusSlot::Bluetooth,
                StatusSlot::Battery,
                StatusSlot::PowerProfile,
            ],
            "the pill's order, only the present states"
        );

        // One icon at a time: each gate is its own — a Wi-Fi-only
        // machine grows by exactly one icon slot and nothing else.
        let mut s = state();
        s.wifi = Some(crate::wifi::WifiState { enabled: false, networks: Vec::new() });
        let islands = layout(&s);
        let island = islands
            .iter()
            .find(|i| i.modules.iter().any(|m| m == "audio"))
            .expect("audio island");
        let status: Vec<&IslandItem> = island
            .items
            .iter()
            .filter(|item| matches!(item, IslandItem::Status { .. }))
            .collect();
        assert_eq!(status.len(), 1, "exactly the Wi-Fi icon");

        // The icons live INSIDE the audio module: the island list keeps
        // its module order, so an existing config never re-orders.
        assert_eq!(island.modules.last().map(String::as_str), Some("audio"));
    }

    #[test]
    fn audio_indicators_stay_visible_when_devices_are_unavailable() {
        // S4: both indicators are always visible — unavailable devices
        // draw dimmed, the island never drops.
        let mut s = state();
        s.audio = audio::AudioState::default();
        let islands = layout(&s);
        let island = islands
            .iter()
            .find(|i| i.modules.iter().any(|m| m == "audio"))
            .expect("audio island must not hide when unavailable");
        assert_eq!(island.modules, vec!["notifications", "audio"]);
    }

    #[test]
    fn audio_joins_custom_slot_lists_only_when_declared() {
        // S5: a custom module list keeps its layout untouched; the audio
        // indicators appear only where the document slots them.
        let doc = Document::parse(
            "[module.clock]\ntype = \"clock\"\n\n[[slot]]\nmodules = [\"clock\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let islands =
            layout_bar(&doc, &theme, &state(), BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(ids(&islands), vec!["clock"]);

        let doc = Document::parse(
            "[module.clock]\ntype = \"clock\"\n[module.snd]\ntype = \"audio\"\n\n\
             [[slot]]\nmodules = [\"clock\"]\n\n[[slot]]\nmodules = [\"snd\"]\n",
        )
        .expect("document");
        let islands =
            layout_bar(&doc, &theme, &state(), BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(ids(&islands), vec!["clock", "snd"]);
    }

    #[test]
    fn media_island_sits_between_focused_app_and_clock() {
        // S2: the default config slots the media island after the focused
        // app; a playing player makes it appear there.
        let mut s = state();
        s.media = vec![media::PlayerState {
            identity: "spotify".into(),
            status: media::PlaybackStatus::Playing,
            track: media::TrackMeta {
                title: "Fake Song".into(),
                artists: vec!["Fake Artist".into()],
                ..Default::default()
            },
            ..Default::default()
        }];
        let islands = layout(&s);
        assert_eq!(
            ids(&islands),
            vec!["workspaces", "focused_app", "media", "clock", "notifications,audio"],
            "media takes its slotted position (tray empty in this fixture)"
        );
        let island = islands.iter().find(|i| i.modules == vec!["media"]).expect("media island");
        let IslandItem::Media { text, .. } = &island.items[0] else {
            panic!("expected the media item");
        };
        assert_eq!(text, "Fake Song · Fake Artist");
    }

    #[test]
    fn media_slot_without_playback_is_identical_to_a_config_without_it() {
        // S2 differential: with no player playing, the default config with
        // the media module laid out EXACTLY like a config without it — the
        // island hides, it never reserves space. Compared as full islands
        // (rects, items, module regions), not just ids. The `slot` field
        // itself legitimately shifts (the slot is REMOVED from the config,
        // so later slots renumber) — geometry must not.
        let theme = default_theme().expect("theme");
        let mut without = default_document().expect("default document");
        without.modules.remove("media");
        without.slots.retain(|slot| !slot.modules.iter().any(|id| id == "media"));
        let strip_slots = |mut islands: Vec<IslandLayout>| {
            for island in &mut islands {
                island.slot = 0;
            }
            islands
        };
        let with_media = layout(&state());
        let without_media = layout_bar(&without, &theme, &state(), BAR_WIDTH, &mut measure())
            .expect("layout");
        assert_eq!(strip_slots(with_media), strip_slots(without_media));
    }

    #[test]
    fn paused_players_take_no_space_but_stay_in_state() {
        // S2: paused is not active playback — the island hides. The player
        // itself stays in BarState for the control-center panel (T4); the
        // island's hiding must not delete it.
        let mut s = state();
        s.media = vec![media::PlayerState {
            identity: "amberol".into(),
            status: media::PlaybackStatus::Paused,
            track: media::TrackMeta { title: "Song".into(), ..Default::default() },
            ..Default::default()
        }];
        let theme = default_theme().expect("theme");
        let mut without = default_document().expect("default document");
        without.modules.remove("media");
        without.slots.retain(|slot| !slot.modules.iter().any(|id| id == "media"));
        let strip_slots = |mut islands: Vec<IslandLayout>| {
            for island in &mut islands {
                island.slot = 0;
            }
            islands
        };
        let islands = layout(&s);
        let without_media = layout_bar(&without, &theme, &s, BAR_WIDTH, &mut measure())
            .expect("layout");
        assert_eq!(strip_slots(islands), strip_slots(without_media), "paused shows nothing");
        assert_eq!(s.media.len(), 1, "paused player retained for T4");
    }

    fn playing_player() -> media::PlayerState {
        media::PlayerState {
            identity: "spotify".into(),
            status: media::PlaybackStatus::Playing,
            track: media::TrackMeta {
                title: "Fake Song".into(),
                artists: vec!["Fake Artist".into()],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn media_island_fits_the_actual_available_width() {
        // BLOCK (review): the char cap alone cannot bound the DRAWN width.
        // With a wide metric the media island must refit to the width the
        // OTHER islands actually leave over — and every island must stay
        // inside the strip, while the nonmedia islands keep their exact
        // contents ("preserve nonmedia layout").
        let theme = default_theme().expect("theme");
        let mut wide = FixedMeasure::new(20.0);
        let mut s = state();
        s.media = vec![playing_player()];

        // Wide strip: the full track text fits, nothing is refitted.
        let islands = layout_bar(&default_document().expect("doc"), &theme, &s, 1600.0, &mut wide)
            .expect("layout");
        let media = islands.iter().find(|i| i.modules == vec!["media"]).expect("media island");
        let IslandItem::Media { text, .. } = &media.items[0] else {
            panic!("expected the media item");
        };
        assert_eq!(text, "Fake Song · Fake Artist");
        assert!(media.rect.right() <= 1600.0);

        // Narrow strip: the same players, a genuinely different output
        // width — the island must refit to the actual leftover width.
        let narrow = layout_bar(&default_document().expect("doc"), &theme, &s, 1000.0, &mut wide)
            .expect("layout");
        for island in &narrow {
            assert!(
                island.rect.right() <= 1000.0,
                "island {:?} overflows the 1000px strip: {}",
                island.modules,
                island.rect.right()
            );
        }
        let media_narrow = narrow.iter().find(|i| i.modules == vec!["media"]).expect("still fits");
        let IslandItem::Media { text, .. } = &media_narrow.items[0] else {
            panic!("expected the fitted media item");
        };
        assert!(text.ends_with('…'), "refitted text is marked: {text}");
        assert!(media_narrow.rect.width < media.rect.width, "narrower than the wide bar's island");
        assert!(
            media_narrow.rect.x != media.rect.x,
            "a different output width must produce genuinely different geometry"
        );
        // Nonmedia islands keep their exact widths (fit touches media only).
        let widths = |islands: &[IslandLayout]| islands.iter().map(|i| (i.modules.clone(), i.rect.width)).collect::<Vec<_>>();
        let (wide_nonmedia, narrow_nonmedia) = (widths(&islands), widths(&narrow));
        for (wide_island, narrow_island) in wide_nonmedia.iter().zip(narrow_nonmedia.iter()) {
            if wide_island.0 == vec!["media"] || narrow_island.0 == vec!["media"] {
                continue;
            }
            assert_eq!(wide_island, narrow_island, "nonmedia islands keep their layout");
        }
    }

    #[test]
    fn media_mixed_slot_fits_with_once_only_nonmedia_accounting() {
        // BLOCK (review): in a mixed [notifications, media] slot the
        // island's nonmedia width was subtracted from the media budget
        // TWICE (once in the strip total, once per island), so media had
        // to fit double overhead — fitting a shorter text than the strip
        // really holds, or omitting entirely. The boundary: exactly the
        // widths once-only accounting yields.
        let doc = Document::parse(
            "[module.notif]\ntype = \"notifications\"\n[module.media]\ntype = \"media\"\n\n\
             [[slot]]\nmodules = [\"notif\", \"media\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let mut s = test_bar_state();
        s.media = vec![media::PlayerState {
            identity: "spotify".into(),
            status: media::PlaybackStatus::Playing,
            track: media::TrackMeta {
                title: "Song".into(),
                artists: vec!["Artist".into()],
                ..Default::default()
            },
            ..Default::default()
        }];
        let mut measure = FixedMeasure::new(10.0);

        // Tight strip: bell 44px, text "Song · Artist" = 130px, no gaps.
        // Once-only: module_available = 100 - 44 = 56 → max text 28px →
        // only "S…" fits → the media module STAYS at 44 + 48 = 92px.
        // Double-subtraction would leave 12px for the module — below the
        // ellipsis floor — dropping media entirely.
        let islands = layout_bar(&doc, &theme, &s, 100.0, &mut measure).expect("layout");
        assert_eq!(islands.len(), 1, "the mixed island survives the refit");
        assert_eq!(islands[0].modules, vec!["notif", "media"], "media fits only once-only");
        let IslandItem::Media { text, .. } = islands[0]
            .items
            .iter()
            .find(|item| matches!(item, IslandItem::Media { .. }))
            .expect("media item")
        else {
            panic!("expected the fitted media item");
        };
        assert_eq!(text, "S…");
        assert_eq!(islands[0].rect.width, 92.0);
        assert!(islands[0].rect.right() <= 100.0);

        // Roomier strip: module_available = 200 - 44 = 156 → max text
        // 128px → 11 kept chars + ellipsis. Double-subtraction (156 - 44)
        // would fit only 7 kept chars — a visibly shorter text.
        let islands = layout_bar(&doc, &theme, &s, 200.0, &mut measure).expect("layout");
        assert_eq!(islands.len(), 1);
        let IslandItem::Media { text, .. } = islands[0]
            .items
            .iter()
            .find(|item| matches!(item, IslandItem::Media { .. }))
            .expect("media item")
        else {
            panic!("expected the fitted media item");
        };
        assert_eq!(text, "Song · Arti…", "the longest text the strip actually holds");
        assert_eq!(islands[0].rect.width, 192.0, "exact once-only width");
        assert!(islands[0].rect.right() <= 200.0);
    }

    #[test]
    fn media_island_is_omitted_when_the_bar_cannot_hold_it() {
        // BLOCK (review): when even the ellipsis cannot fit the leftover
        // width, media omits itself and the bar is EXACTLY the media-less
        // baseline (full island equality) — the nonmedia layout and the
        // controls (bell, audio chips, tray) are untouched.
        let theme = default_theme().expect("theme");
        let mut wide = FixedMeasure::new(20.0);
        let mut s = state();
        s.media = vec![playing_player()];

        let mut without = default_document().expect("default document");
        without.modules.remove("media");
        without.slots.retain(|slot| !slot.modules.iter().any(|id| id == "media"));
        let baseline = layout_bar(&without, &theme, &s, 700.0, &mut wide).expect("layout");

        let islands = layout_bar(&default_document().expect("doc"), &theme, &s, 700.0, &mut wide)
            .expect("layout");
        let strip_slots = |mut islands: Vec<IslandLayout>| {
            for island in &mut islands {
                island.slot = 0;
            }
            islands
        };
        assert_eq!(strip_slots(islands), strip_slots(baseline), "media omitted entirely");
    }

    #[test]
    fn media_text_truncates_at_the_shared_bound() {
        // The island text goes through the same truncate helper as the
        // focused-app title: over-long metadata cannot stretch the bar.
        let module = crate::media_ui::MediaModule::new("media");
        let mut s = test_bar_state();
        s.media = vec![media::PlayerState {
            identity: "spotify".into(),
            status: media::PlaybackStatus::Playing,
            track: media::TrackMeta {
                title: "Una canción con un título bastante largo de lo razonable".into(),
                ..Default::default()
            },
            ..Default::default()
        }];
        let theme = default_theme().expect("theme");
        let content = module.content(&s, &theme, &mut measure(), BAR_WIDTH).expect("playing");
        let IslandItem::Media { text, .. } = &content.items[0] else {
            panic!("expected the media item");
        };
        assert!(text.ends_with('…'), "expected an ellipsis, got {text}");
        assert!(
            text.chars().count() <= crate::media_ui::MEDIA_TEXT_MAX + 1,
            "bounded, got {} chars",
            text.chars().count()
        );
    }

    #[test]
    fn module_rects_are_module_local() {
        // [audio, focused_app] in one island: each module's region covers
        // only its own content, so island-mates can never overlay each
        // other. Standalone islands keep region == island.
        let doc = Document::parse(
            "[module.snd]\ntype = \"audio\"\n[module.app]\ntype = \"focused_app\"\n\n\
             [[slot]]\nmodules = [\"snd\", \"app\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let mut s = state();
        s.focused_app_has_icon = true;
        let islands =
            layout_bar(&doc, &theme, &s, BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(islands.len(), 1);
        let island = &islands[0];
        assert_eq!(
            island.module_rects.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            vec!["snd", "app"]
        );
        let (snd, app) = (island.module_rects[0].1, island.module_rects[1].1);
        assert_eq!(snd.x, island.rect.x, "first module starts at the island origin");
        assert_eq!(app.x, snd.x + snd.width, "app region starts after audio");
        assert_eq!(app.x + app.width, island.rect.right(), "regions tile the island");
        // Icon-only app region: 16px icon slot + padding, never wider.
        assert_eq!(app.width, APP_ICON_DRAW + theme.island.text_padding * 2.0);

        // Standalone: the app region is the whole island, so the old
        // island-centered placement is preserved exactly.
        let doc = Document::parse(
            "[module.app]\ntype = \"focused_app\"\n\n[[slot]]\nmodules = [\"app\"]\n",
        )
        .expect("document");
        let islands =
            layout_bar(&doc, &theme, &s, BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(islands[0].module_rects[0].1, islands[0].rect);
    }

    #[test]
    fn notifications_module_renders_the_bell_chip() {
        let islands = layout(&state());
        // The default config composes the bell into the tray slot; the
        // bell always has content, so the slot never drops.
        let tray_island = islands
            .iter()
            .find(|i| i.modules.iter().any(|m| m == "notifications"))
            .expect("bell island");
        let Some(IslandItem::Bell { rect }) = tray_island.items.first() else {
            panic!("expected a bell item");
        };
        assert_eq!(rect.width, APP_ICON_DRAW);
        // F10: the audio chips share the island now, so its width is the
        // bell chip plus the speaker/mic pair, with padding around both.
        assert_eq!(
            tray_island.rect.width,
            APP_ICON_DRAW * 3.0 + AUDIO_ICON_GAP + default_theme().unwrap().island.text_padding * 4.0
        );
    }

    #[test]
    fn focused_app_show_title_modes() {
        let theme = default_theme().expect("default theme");
        let mut s = state();
        s.focused_app_title = "(5) ¿VUELVE SKARNER? | League of Legends".into();

        // Default (icon-only): no text items, island is just the padding.
        let module = FocusedAppModule::new("focused_app", true, false);
        let content = module
            .content(&s, &theme, &mut measure(), BAR_WIDTH)
            .expect("island");
        assert!(content.items.is_empty());
        assert_eq!(content.width, 28.0);

        // show_title: the page title; over-long titles truncate at 40
        // chars with an ellipsis, exactly-40 pass through untouched.
        let module = FocusedAppModule::new("focused_app", true, true);
        let content = module
            .content(&s, &theme, &mut measure(), BAR_WIDTH)
            .expect("island");
        let IslandItem::Text { text, .. } = &content.items[0] else {
            panic!("expected title text");
        };
        assert_eq!(text, "(5) ¿VUELVE SKARNER? | League of Legends");

        let long = "x".repeat(50);
        s.focused_app_title = long;
        let content = module
            .content(&s, &theme, &mut measure(), BAR_WIDTH)
            .expect("island");
        let IslandItem::Text { text, .. } = &content.items[0] else {
            panic!("expected truncated text");
        };
        assert_eq!(text.chars().count(), 40);
        assert!(text.ends_with('…'));

        // Empty title falls back to the app name.
        s.focused_app_title = String::new();
        let content = module
            .content(&s, &theme, &mut measure(), BAR_WIDTH)
            .expect("island");
        let IslandItem::Text { text, .. } = &content.items[0] else {
            panic!("expected fallback text");
        };
        assert_eq!(text, "Firefox");
    }

    #[test]
    fn no_focused_app_drops_the_middle_island() {
        let mut state = state();
        state.focused_app = None;
        let islands = layout(&state);
        assert_eq!(islands.len(), 3);
        assert_eq!(ids(&islands), vec!["workspaces", "clock", "notifications,audio"]);
        // Still centered after the drop.
        let first = islands[0].rect;
        let last = islands[2].rect;
        assert!((first.x - (BAR_WIDTH - last.right())).abs() < 1e-4);
    }

    #[test]
    fn empty_focused_app_string_also_hides_the_island() {
        let mut state = state();
        state.focused_app = Some(String::new());
        assert_eq!(
            ids(&layout(&state)),
            vec!["workspaces", "clock", "notifications,audio"]
        );
    }

    #[test]
    fn hide_empty_can_be_disabled_in_the_config() {
        let doc = Document::parse(
            "[module.app]\ntype = \"focused_app\"\nhide_empty = false\n\n[[slot]]\nmodules = [\"app\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let mut state = state();
        state.focused_app = None;
        let islands = layout_bar(&doc, &theme, &state, BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(islands.len(), 1);
        assert_eq!(islands[0].rect.width, 28.0);
    }

    const TRAY_DOC: &str = "[module.tray]\ntype = \"tray\"\n\n[[slot]]\nmodules = [\"tray\"]\n";

    #[test]
    fn tray_island_has_one_slot_per_icon_and_hides_when_empty() {
        let doc = Document::parse(TRAY_DOC).expect("document");
        let theme = default_theme().expect("theme");

        let mut state = state();
        let islands =
            layout_bar(&doc, &theme, &state, BAR_WIDTH, &mut measure()).expect("layout");
        assert!(islands.is_empty(), "an empty tray hides its island");

        state.tray = vec!["a".into(), "b".into()];
        let islands =
            layout_bar(&doc, &theme, &state, BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(islands.len(), 1);
        assert_eq!(ids(&islands), vec!["tray"]);
        // Two 18px icons, one 6px gap and 10px padding on each side.
        assert_eq!(islands[0].rect.width, 2.0 * 18.0 + 6.0 + 20.0);
        assert_eq!(islands[0].rect.height, 30.0);

        let icons: Vec<&IslandItem> = islands[0]
            .items
            .iter()
            .filter(|item| matches!(item, IslandItem::Icon { .. }))
            .collect();
        assert_eq!(icons.len(), 2);
        let IslandItem::Icon { rect, key } = icons[0] else {
            unreachable!()
        };
        assert_eq!(key, "a");
        assert_eq!(
            *rect,
            Rect::new(islands[0].rect.x + 10.0, 5.0 + (30.0 - 18.0) / 2.0, 18.0, 18.0)
        );
        let IslandItem::Icon { rect, key } = icons[1] else {
            unreachable!()
        };
        assert_eq!(key, "b");
        assert_eq!(rect.x, islands[0].rect.x + 10.0 + 18.0 + 6.0);
    }

    #[test]
    fn tray_icon_size_is_configurable() {
        let doc = Document::parse(
            "[module.tray]\ntype = \"tray\"\nicon_size = 22\n\n[[slot]]\nmodules = [\"tray\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let mut state = state();
        state.tray = vec!["a".into()];
        let islands =
            layout_bar(&doc, &theme, &state, BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(islands[0].rect.width, 22.0 + 20.0);
        let IslandItem::Icon { rect, .. } = &islands[0].items[0] else {
            panic!("expected a tray icon")
        };
        assert_eq!((rect.width, rect.height), (22.0, 22.0));
        assert_eq!(rect.y, 5.0 + (30.0 - 22.0) / 2.0);
    }

    #[test]
    fn bad_tray_icon_size_is_an_error() {
        let doc = Document::parse(
            "[module.tray]\ntype = \"tray\"\nicon_size = \"big\"\n\n[[slot]]\nmodules = [\"tray\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let err = layout_bar(&doc, &theme, &state(), BAR_WIDTH, &mut measure())
            .expect_err("icon_size must be a number");
        assert_eq!(
            err,
            LayoutError::ParamType {
                module: "tray".into(),
                param: "icon_size".into(),
                expected: "number",
                found: "string"
            }
        );
    }

    #[test]
    fn workspaces_are_filtered_by_output() {
        let mut state = state();
        state.workspaces.push(WorkspaceState::new(3, 1, false, "HDMI-A-1"));
        state.output = Some("DP-2".into());
        let islands = layout(&state);
        let chips = islands[0]
            .items
            .iter()
            .filter(|item| matches!(item, IslandItem::Chip { .. }))
            .count();
        assert_eq!(chips, 2, "only the DP-2 workspaces are shown");
    }

    #[test]
    fn empty_workspace_list_still_produces_the_padded_island() {
        let mut state = state();
        state.workspaces.clear();
        let islands = layout(&state);
        assert_eq!(islands[0].rect.width, 20.0);
        assert!(islands[0].items.is_empty());
    }

    #[test]
    fn slots_are_honored_in_document_order() {
        let doc = Document::parse(
            "[module.clock]\ntype = \"clock\"\n[module.ws]\ntype = \"workspaces\"\n\n\
             [[slot]]\nmodules = [\"clock\"]\n\n[[slot]]\nmodules = [\"ws\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let islands =
            layout_bar(&doc, &theme, &state(), BAR_WIDTH, &mut measure()).expect("layout");
        assert_eq!(ids(&islands), vec!["clock", "ws"]);
    }

    #[test]
    fn bad_module_parameter_is_an_error() {
        let doc = Document::parse(
            "[module.app]\ntype = \"focused_app\"\nhide_empty = 3\n\n[[slot]]\nmodules = [\"app\"]\n",
        )
        .expect("document");
        let theme = default_theme().expect("theme");
        let err = layout_bar(&doc, &theme, &state(), BAR_WIDTH, &mut measure())
            .expect_err("hide_empty must be a bool");
        assert_eq!(
            err,
            LayoutError::ParamType {
                module: "app".into(),
                param: "hide_empty".into(),
                expected: "bool",
                found: "number"
            }
        );
    }

    #[test]
    fn rect_contains_is_half_open() {
        let rect = Rect::new(10.0, 5.0, 20.0, 30.0);
        assert!(rect.contains(10.0, 5.0));
        assert!(rect.contains(29.9, 34.9));
        assert!(!rect.contains(30.0, 20.0));
        assert!(!rect.contains(20.0, 35.0));
    }
}
