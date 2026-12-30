//! F15 T7: the controls, notifications and session panels — the pinned
//! caelestia-ink `control.rs` + `side.rs` @ 5bed682 restated on the shell's
//! rendering machinery, the same move [`crate::render::dashboard`] made for
//! the reference dashboard.
//!
//! The reference splits these across two files: `control.rs` is the drawer
//! beside the bar (percentage `level` rows for volume, microphone and
//! brightness) and `side.rs` owns the right edge — the notification corner
//! and the session menu. This module owns all three as [`Panel`] pages:
//! [`layout_controls`] is pure page-local geometry for hit testing,
//! [`paint_controls`] draws a panel into any pixmap at any scale through a
//! clip [`Mask`] of the shown box, and the measured heights
//! ([`controls_panel_height`], [`notes_panel_height`]) feed the drawer
//! size re-measure the T5 spans consume.
//!
//! Everything visible binds to real shell state or degrades the way the
//! reference itself degrades. Reactive today: the speaker and microphone
//! levels ([`BarModel::audio`] — linear volume, mute and the mic's stale
//! flag through the audio panel's exact `mute_row_display` gating), the
//! brightness level ([`BarModel::brightness`], the gamma rig's 20..=100
//! range), the notification cards ([`BarModel::notif_center`]: summary,
//! relative time, detail — plus the do-not-disturb switch and the clear
//! action) and the session buttons. Waiting for state, drawn as the
//! reference draws missing data: an unavailable device draws a bare dimmed
//! groove with no fill, handle or percentage (the F10 panel's disabled
//! rule), the microphone row hides entirely without a source, and without
//! an open center the corner shows the reference's own empty
//! "No notifications" card. Nothing is invented.
//!
//! The press contract routes through the shell's EXISTING command paths —
//! this module invents none. A level press sends
//! [`audio::AudioCommand::SetVolume`] only when the device is available
//! (the panel's drag-commit rule), an icon press sends
//! [`audio::AudioCommand::ToggleMute`] through the same gating the F10
//! mute rows use (unavailable and stale devices never retry), the DND
//! switch sends [`notifications::Command::SetDnd`], and session actions
//! map through [`SessionCommand::power_action`] — the exact arms of
//! `main::run_power_action` (niri quit, systemctl suspend/reboot/poweroff).
//!
//! Deliberate divergences, all documented:
//!
//! - **No Wayland code in this module.** The wiring lives in the
//!   desktop: since T7 the drawer state owns the Controls drawer, the
//!   session/notifications spans paint these pages, the desktop's
//!   pointer router consumes the layouts below, and the rail Status
//!   button opens the controls drawer. This slice stays the pure
//!   geometry, pixels and press APIs that wiring consumes.
//! - The reference session menu's **Lock** and **Hibernate** have no
//!   existing command path in the shell (no lock-screen integration, no
//!   hibernate arm in `run_power_action`). The buttons draw exactly like
//!   the reference and expose typed targets, but [`session_command`]
//!   returns `None` for them — an inert press, never a new command path.
//! - [`BarModel::notif_center`] rows carry summary · time · detail only:
//!   the cards draw those three lines (the reference's image, per-note
//!   action pills and expansion chevron wait for a richer row model), so
//!   a card press means dismiss-via-index — the F9 center's exact row
//!   path — and the header's Clear all targets the shell's history
//!   clear.
//! - The brightness level maps the gamma rig's 20..=100 range (the
//!   popout slider's floor), not the reference's 0..=100.
//! - Volume percent follows the OSD's label rule (`linear * 100`); the
//!   groove spans linear 0.0..=1.0 like the F10 panel's slider, so an
//!   over-driven (>100%) sink fills full and labels the real percent.
//! - Icons are hand-drawn glyphs (rail/dashboard convention) at the
//!   reference's sizes instead of theme lookups: deterministic pixels in
//!   every test environment. The reference's `medium`/`mono` weights have
//!   no [`TextSpec`] slot; text uses the configured sans at the pinned
//!   sizes.
//! - The corner's list draws the rows that fit the reference's 480px
//!   viewport ([`MAX_ROWS`]); scrolling has no implementation — rows
//!   past the cap stay unpainted — and the measured
//!   [`notes_panel_height`] covers exactly that drawn stack.
//!
//! No Wayland input code here: [`ControlsLayout::hit_at`],
//! [`ControlsLayout::slider_value_at`] and the press functions are the
//! click API the desktop's pointer router consumes.

use crate::audio::{self, Device, DeviceState};
use crate::desktop::drawer::{NOTES_WIDTH, SESSION_SIZE};
use crate::notifications;
use crate::theme::Rgba;
use tiny_skia::PathBuilder;

use super::{dimmed, rgba, rounded_rect, BarConfig, BarModel, Rect, TextEngine, TextSpec};

// --- pinned measurements (pinned `control.rs` + `side.rs` @ 5bed682) ----

/// The controls drawer's width beside the bar (reference `control::BODY`).
pub const BODY: f32 = 340.0;
/// The reference page's horizontal padding (`padding(PAD, PAD)`).
const PAD: f32 = 14.0;
/// `BODY - 2 * PAD` — every row's width.
const INNER: f32 = 312.0;
/// The page clamps past this height, which keeps the drawer on a 1080px
/// screen (reference `control::MAX_H`).
pub const MAX_H: f32 = 940.0;
/// One percentage level's row height (reference `level`'s 36px row).
pub const LEVEL_H: f32 = 36.0;
/// The vertical gap between a page's stacked sections (the reference
/// `Column::gap(12)`).
const SECTION_GAP: f32 = 12.0;
/// The level row's icon button: an 18px glyph + 7px padding, radius 14.
const ICON_BTN: f32 = 32.0;
const ICON_BTN_RADIUS: f32 = 14.0;
const LEVEL_GAP: f32 = 10.0;
/// The percentage column's width, right-aligned (reference 40px).
const PCT_W: f32 = 40.0;
/// The level groove: `INNER - icon - gaps - pct` wide, 12px tall.
const GROOVE_W: f32 = INNER - ICON_BTN - 2.0 * LEVEL_GAP - PCT_W;
const GROOVE_H: f32 = 12.0;
const GROOVE_RADIUS: f32 = 6.0;
/// The slider handle disc (reference `handle_style` 20px, ACCENT_DEEP).
const HANDLE: f32 = 20.0;
/// The corner's left padding (`padding_left(14)`); the card column.
const NOTES_LEFT: f32 = 14.0;
/// The note card's width: `NOTES_W - 14 - 20` (reference `CARD_W`).
pub const CARD_W: f32 = NOTES_WIDTH - NOTES_LEFT - 20.0;
/// The corner's top padding: the frame border band + 12
/// (`padding_top(BORDER + 12)`, border 6).
pub const NOTES_TOP: f32 = 18.0;
/// The center header's height (reference `center_header`).
const HEADER_H: f32 = 32.0;
/// One note card's measured height: the pinned card stack's 12px padding
/// + the 34px icon disc (which governs over the two text lines) + 12px.
pub const NOTE_CARD_H: f32 = 58.0;
/// The "No notifications" empty card's height (reference `empty`).
pub const EMPTY_H: f32 = 48.0;
/// The list's gap (reference `Column::gap(8)` for cards, header below).
const LIST_GAP: f32 = 8.0;
/// The list scrolls past this height (reference `side::LIST_MAX`).
pub const LIST_MAX: f32 = 480.0;
/// The rows that fit the pinned viewport: `n * 58 + (n-1) * 8 <= 480`.
pub const MAX_ROWS: usize = 7;
/// The reference leaves 16px below the cards (`notes_height` margin).
const NOTES_MARGIN: f32 = 16.0;
/// A session button's side; the menu stacks six around the seal
/// (reference `side::KEY`).
pub const KEY: f32 = 56.0;
/// The session menu's stack gap (reference `Column::gap(12)`).
const SESSION_GAP: f32 = 12.0;
/// The session page's content width: the 88px box less the border band
/// (6) — the buttons center in it.
const SESSION_INNER: f32 = SESSION_SIZE.0 - 6.0;
/// The card style the reference reuses everywhere (`CARD_STYLE`).
const CARD_RADIUS: f32 = 18.0;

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

/// The panels' palette slots: Ink tokens with theme fallbacks, so a
/// config without the extra tokens still paints legibly (the dashboard's
/// `DashPalette` convention, trimmed to the slots these pages paint).
#[derive(Clone, Copy)]
struct ControlsPalette {
    /// Token `card` (reference CARD / CARD_STYLE).
    card: Rgba,
    /// Token `pill` (reference PILL): slider grooves, icon buttons, the
    /// switch's off track, the note cards' icon discs.
    pill: Rgba,
    /// Token `fg` (reference INK).
    ink: Rgba,
    /// Token `muted` (reference MUTED).
    muted: Rgba,
    /// Token `accent` (reference ACCENT): the cinnabar.
    accent: Rgba,
    /// Token `accent_deep` (reference ACCENT_DEEP): slider handles.
    accent_deep: Rgba,
    /// Token `on_accent` (reference ON_ACCENT).
    on_accent: Rgba,
    /// Token `umber` (reference UMBER): the level fill.
    umber: Rgba,
}

impl ControlsPalette {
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
            pill: or("pill", theme.card),
            ink: or("fg", theme.fg),
            muted: theme.muted,
            accent: theme.accent,
            accent_deep: or("accent_deep", theme.accent),
            on_accent: or("on_accent", theme.on_accent),
            umber: or("umber", theme.muted),
        }
    }
}

// --- model --------------------------------------------------------------

/// The three panels the reference drives from the bar's edges, plus
/// F16's OSD panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    /// The level rows beside the bar (reference `control.rs`).
    Controls,
    /// The notification corner (reference `side::notifications`).
    Notifications,
    /// The session menu on the right edge (reference `side::session`).
    Session,
    /// The OSD panel on the right edge (F16 S7, reference
    /// `modules/osd/Content.qml`): two vertical filled sliders —
    /// speaker volume and brightness, the mic staying off by default —
    /// wrapped in the reference's `Tokens.padding.large` with
    /// `Tokens.spacing.medium` between them.
    Osd,
}

/// The OSD page's pinned box `(width, height)` — the reference tokens
/// verbatim: two `sizes.osd.sliderWidth × sliderHeight` (30×150)
/// sliders, `spacing.medium` (12) apart, wrapped in `padding.large`
/// (16) on every side: 62 × 344. The drawer geometry imports this, so
/// the spans and the pixels can never disagree.
pub const OSD_PAD: f32 = 16.0; // Tokens.padding.large
pub const OSD_GAP: f32 = 12.0; // Tokens.spacing.medium
pub const OSD_SLIDER: (f32, f32) = (30.0, 150.0); // Tokens.sizes.osd.slider
pub const OSD_PAGE: (f32, f32) = (
    OSD_SLIDER.0 + 2.0 * OSD_PAD,
    2.0 * OSD_SLIDER.1 + OSD_GAP + 2.0 * OSD_PAD,
);

/// One session action (reference `side::Action`, its `ACTIONS` order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAction {
    Lock,
    Logout,
    PowerOff,
    Suspend,
    Hibernate,
    Reboot,
}

/// Reference `ACTIONS` order: three above the seal, three below.
pub const SESSION_ACTIONS: [SessionAction; 6] = [
    SessionAction::Lock,
    SessionAction::Logout,
    SessionAction::PowerOff,
    SessionAction::Suspend,
    SessionAction::Hibernate,
    SessionAction::Reboot,
];

impl SessionAction {
    /// The reference `ACTIONS` accessible name.
    pub fn name(self) -> &'static str {
        match self {
            SessionAction::Lock => "Lock",
            SessionAction::Logout => "Log out",
            SessionAction::PowerOff => "Shut down",
            SessionAction::Suspend => "Suspend",
            SessionAction::Hibernate => "Hibernate",
            SessionAction::Reboot => "Restart",
        }
    }
}

/// The session commands the shell already routes — the exact arms of
/// `main::run_power_action` (niri quit for logout, systemctl for the
/// power actions). Lock and Hibernate have no existing path, so
/// [`session_command`] never returns a command for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCommand {
    /// The niri socket `Quit` action (`run_power_action` arm 0).
    Logout,
    /// `systemctl suspend` (arm 1).
    Suspend,
    /// `systemctl reboot` (arm 2).
    Reboot,
    /// `systemctl poweroff` (arm 3).
    PowerOff,
}

impl SessionCommand {
    /// The `run_power_action` arm this command routes through.
    pub fn power_action(self) -> usize {
        match self {
            SessionCommand::Logout => 0,
            SessionCommand::Suspend => 1,
            SessionCommand::Reboot => 2,
            SessionCommand::PowerOff => 3,
        }
    }
}

/// The session command one session press means, routed through the
/// shell's existing power paths (`main::run_power_action` — see
/// [`SessionCommand::power_action`]). Lock and Hibernate have no existing
/// command path, so they return `None`: the press is inert, never a new
/// command path (the module docs).
pub fn session_command(action: SessionAction) -> Option<SessionCommand> {
    match action {
        SessionAction::Logout => Some(SessionCommand::Logout),
        SessionAction::Suspend => Some(SessionCommand::Suspend),
        SessionAction::Reboot => Some(SessionCommand::Reboot),
        SessionAction::PowerOff => Some(SessionCommand::PowerOff),
        // No existing command path: the press stays inert, never a new
        // command path (the module docs).
        SessionAction::Lock | SessionAction::Hibernate => None,
    }
}

/// What one level press means: [`audio::AudioCommand::SetVolume`] with the
/// groove fraction as linear volume — only when the device is available
/// (the F10 panel's drag-commit rule: a disabled control never retries).
/// The fraction clamps into `0.0..=1.0`; the backend clamps again.
pub fn volume_press(available: bool, fraction: f64, device: Device) -> Option<audio::AudioCommand> {
    if !available {
        return None;
    }
    Some(audio::AudioCommand::SetVolume(device, fraction.clamp(0.0, 1.0)))
}

/// What one level icon press means: [`audio::AudioCommand::ToggleMute`]
/// through the F10 mute rows' exact gating — an unavailable device and a
/// stale mic never retry (R1-1). `None` on a non-actionable device.
pub fn mute_press(state: &DeviceState, mic_stale: bool, device: Device) -> Option<audio::AudioCommand> {
    // The F10 mute rows' gating, verbatim: an unavailable device and a
    // stale mic never retry (R1-1: a stale mic state must not be backed
    // blindly).
    let stale = matches!(device, Device::Mic) && mic_stale;
    if !state.available || stale {
        return None;
    }
    Some(audio::AudioCommand::ToggleMute(device))
}

/// The DND switch's command: [`notifications::Command::SetDnd`] with the
/// flipped flag — the existing daemon command path.
pub fn dnd_press(dnd: bool) -> notifications::Command {
    notifications::Command::SetDnd(!dnd)
}

/// The brightness value one groove fraction means, in the gamma rig's
/// 20..=100 percent range (`SLIDER_MIN`..`SLIDER_MAX`) — the value
/// `main::store_brightness` writes. The fraction clamps into `0.0..=1.0`.
pub fn brightness_press(fraction: f64) -> f32 {
    let fraction = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { 0.0 } as f32;
    20.0 + fraction * 80.0
}

/// What a click on a panel means. Note presses carry the row INDEX the
/// drawn list rendered — the F9 center's dismiss-by-index path; session
/// presses carry the typed action for [`session_command`].
#[derive(Clone, Debug, PartialEq)]
pub enum ControlTarget {
    /// The level row's icon button: toggle this device's mute.
    Mute { device: Device },
    /// A notification card: dismiss via the center's index path.
    Note { index: usize },
    /// The header's do-not-disturb switch.
    Dnd,
    /// The header's Clear all button.
    Clear,
    /// A session button.
    Session(SessionAction),
}

/// One level row's slider: the groove rect, its kind, and the full-row
/// band a press may land in (a 12px groove is no pointer target; the
/// reference Slider takes the whole row's input). `vertical` flips the
/// value axis: the OSD panel's filled sliders resolve fractions down
/// their columns (top = full, bottom = empty), the row sliders across.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlSlider {
    pub groove: Rect,
    pub band: Rect,
    pub kind: SliderKind,
    pub vertical: bool,
}

/// Which state a level slider binds to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliderKind {
    /// The default sink (`BarModel::audio.output`).
    Volume,
    /// The default source (`BarModel::audio.mic`).
    Mic,
    /// The gamma rig's brightness (`BarModel::brightness`, 20..=100).
    Brightness,
}

/// One hit-testable panel region, page-local logical px in
/// [`layout_controls`] and pixmap-local in [`paint_controls`]'s result.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlItem {
    pub rect: Rect,
    pub target: ControlTarget,
}

/// One display-only region, named for tests; the router hovers the
/// drawer as a whole, never one card.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlCard {
    pub name: &'static str,
    pub rect: Rect,
}

/// One panel's layout for a frame. [`layout_controls`] returns it
/// page-local; [`paint_controls`] returns the same layout translated into
/// pixmap-local coordinates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlsLayout {
    /// The shown panel box: `(from, top, width, height)` in the same
    /// coordinate space as the items.
    pub hole: Rect,
    pub items: Vec<ControlItem>,
    pub cards: Vec<ControlCard>,
    pub sliders: Vec<ControlSlider>,
}

impl ControlsLayout {
    /// The item whose region contains the point, if any.
    pub fn hit_at(&self, x: f32, y: f32) -> Option<&ControlItem> {
        self.items
            .iter()
            .find(|item| super::rect_contains(item.rect, x, y))
    }

    /// The slider whose row band contains the point, if any.
    pub fn slider_at(&self, x: f32, y: f32) -> Option<&ControlSlider> {
        self.sliders
            .iter()
            .find(|slider| super::rect_contains(slider.band, x, y))
    }

    /// The groove fraction (0.0..=1.0) for a pointer over one slider,
    /// when the layout has that slider: horizontal rows read `x`, the
    /// OSD panel's vertical columns read `y` (top = full).
    pub fn slider_value_at(&self, kind: SliderKind, x: f32, y: f32) -> Option<f64> {
        let slider = self.sliders.iter().find(|s| s.kind == kind)?;
        if slider.vertical {
            let (gy, gh) = (slider.groove.1, slider.groove.3);
            return Some(((gy + gh - y) / gh.max(1.0)).clamp(0.0, 1.0) as f64);
        }
        let (gx, gw) = (slider.groove.0, slider.groove.2);
        Some(((x - gx) / gw.max(1.0)).clamp(0.0, 1.0) as f64)
    }
}

/// The shown panel box a page paints into: `from..to` along its edge,
/// `depth` into the body — page-local logical px, y always starting at
/// the page's first row (the panel's own origin).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelHole {
    pub from: f32,
    pub to: f32,
    pub depth: f32,
}

impl PanelHole {
    /// The full measured box: pixel proofs paint page-local with this.
    pub fn full(width: f32, depth: f32) -> Self {
        Self { from: 0.0, to: width, depth }
    }
}

/// One level row's display state, derived from the model the drawn page
/// rendered. `fraction` is `Some` only when the control is live; a
/// disabled row draws a bare dimmed groove (never an invented value).
#[derive(Clone, Debug, PartialEq)]
struct LevelState {
    enabled: bool,
    fraction: Option<f32>,
    label: Option<String>,
    /// `None` = no trustworthy mute claim (unavailable, or a stale mic).
    muted: Option<bool>,
    /// Whether the icon button is a live mute toggle (the F10 rows'
    /// `enabled`).
    mute_enabled: bool,
}

/// The speaker level from the model's default output.
fn volume_level(model: &BarModel) -> LevelState {
    level_state(&model.audio.output, false)
}

/// The microphone level from the model's default source. A stale mic
/// keeps a live slider (its volume is harmless to show) but never a mute
/// claim — the F10 panel's R1-1 rule.
fn mic_level(model: &BarModel) -> LevelState {
    level_state(&model.audio.mic, model.audio_mic_stale)
}

/// One device's level display: the F10 panel's exact seams —
/// `slider_display`'s availability rule for the groove (an unavailable
/// device disables it, never a retry, never an invented value) and the
/// mute rows' gating for the icon (a stale mic claims no mute). The
/// label follows the OSD's `linear * 100` rule; the fraction clamps a
/// linear value above 1.0 to a full groove.
fn level_state(device: &DeviceState, stale: bool) -> LevelState {
    let value = device.volume.filter(|_| device.available);
    let fraction = value.map(|v| v.clamp(0.0, 1.0) as f32);
    let label = value.map(|v| format!("{:.0}%", (v * 100.0).round()));
    // The mute rows' gating: unavailable never retries, and a stale mic
    // makes no mute claim (R1-1).
    let mute_enabled = device.available && !stale;
    let muted = mute_enabled.then_some(device.muted);
    LevelState { enabled: device.available, fraction, label, muted, mute_enabled }
}

/// The brightness level from the gamma rig's percentage.
fn brightness_level(model: &BarModel) -> LevelState {
    let pct = model.brightness.clamp(20.0, 100.0);
    LevelState {
        enabled: true,
        fraction: Some((pct - 20.0) / 80.0),
        label: Some(format!("{pct:.0}%")),
        muted: None,
        mute_enabled: false,
    }
}

/// The level rows a panel shows, top to bottom: volume, then the mic
/// when a source is available (the reference hides the row without one),
/// then brightness.
fn levels(model: &BarModel) -> Vec<(SliderKind, LevelState)> {
    let mut rows = vec![(SliderKind::Volume, volume_level(model))];
    if model.audio.mic.available {
        rows.push((SliderKind::Mic, mic_level(model)));
    }
    rows.push((SliderKind::Brightness, brightness_level(model)));
    rows
}

/// The measured controls page height: padding + rows + gaps + padding,
/// clamped at [`MAX_H`] like the reference `height()`.
pub fn controls_panel_height(model: &BarModel) -> f32 {
    let rows = levels(model).len() as f32;
    (PAD + rows * LEVEL_H + (rows - 1.0) * SECTION_GAP + PAD).min(MAX_H)
}

/// The measured corner depth for `rows` cards: 0 with nothing to show
/// while the center is closed (the reference `notes_height` rule), else
/// the top padding + the center header when open + the empty card or the
/// capped card stack + the reference's 16px margin.
pub fn notes_panel_height(rows: usize, center_open: bool) -> f32 {
    let shown = rows.min(MAX_ROWS);
    if shown == 0 && !center_open {
        return 0.0;
    }
    let mut height = NOTES_TOP;
    if center_open {
        height += HEADER_H + LIST_GAP;
    }
    height += if shown == 0 {
        EMPTY_H
    } else {
        shown as f32 * NOTE_CARD_H + (shown - 1) as f32 * LIST_GAP
    };
    height + NOTES_MARGIN
}

/// A panel's measured page box `(width, height)` for its drawer spans.
pub fn panel_size(model: &BarModel, panel: Panel) -> (f32, f32) {
    match panel {
        Panel::Controls => (BODY, controls_panel_height(model)),
        Panel::Notifications => (
            NOTES_WIDTH,
            notes_panel_height(
                model.notif_center.as_ref().map_or(0, |center| center.rows.len()),
                model.notif_center.is_some(),
            ),
        ),
        Panel::Session => SESSION_SIZE,
        Panel::Osd => OSD_PAGE,
    }
}

/// The panel's layout for one frame: pure page-local geometry (no
/// painting, no engine). Hit-test pointers against it after translating
/// them into page coordinates; [`paint_controls`] returns the
/// pixmap-translated layout for the router that prefers surface-local.
pub fn layout_controls(config: &BarConfig, model: &BarModel, panel: Panel) -> ControlsLayout {
    // The layout is all pinned geometry today; the config rides the
    // signature for parity with [`paint_controls`] (the wiring landed
    // on pinned geometry and per-config layout has no caller yet — the
    // dashboard's precedent).
    let _ = config;
    let plan = plan_page(model, panel);
    let (width, height) = panel_size(model, panel);
    ControlsLayout {
        hole: (0.0, 0.0, width, height),
        items: plan.items,
        cards: plan.cards,
        sliders: plan.sliders,
    }
}

/// Paints one panel's page into `pixmap` (device px) clipped to the shown
/// `hole`, at `scale` (logical px × scale, the dashboard's convention),
/// and returns the pixmap-local hit layout.
///
/// The pixmap carries no paper: the drawer body's lit paper comes from
/// `frame::paint_strip` (the T5 bite); the page draws its cards and rows
/// over it, exactly the dashboard-over-strip relationship. Pixels outside
/// the hole — below its shown depth, past its sides on a clamped screen —
/// are never touched, so a mid-animation page stays inside the planned
/// spans.
/// One panel's page: hit items, display cards and sliders, page-local.
#[derive(Clone, Debug, Default)]
struct PagePlan {
    items: Vec<ControlItem>,
    cards: Vec<ControlCard>,
    sliders: Vec<ControlSlider>,
}

/// The pinned header cells of the notification center (reference
/// `center_header`): the DND switch and the Clear all pill sit at the
/// header's right edge, the title and count at its left.
const DND_SWITCH: Rect = (222.0, 22.0, 44.0, 24.0);
const CLEAR_ALL: Rect = (274.0, 21.0, 78.0, 26.0);

fn plan_page(model: &BarModel, panel: Panel) -> PagePlan {
    let mut plan = PagePlan::default();
    match panel {
        Panel::Controls => {
            // The level rows: volume, then the mic when a source is
            // available, then brightness. Each groove gets its full row
            // as the press band; the icon button is a mute hit only when
            // the F10 gating lets a mute through.
            for (index, (kind, state)) in levels(model).iter().enumerate() {
                let row_y = PAD + index as f32 * (LEVEL_H + SECTION_GAP);
                let gx = PAD + ICON_BTN + LEVEL_GAP;
                plan.sliders.push(ControlSlider {
                    groove: (gx, row_y + 12.0, GROOVE_W, GROOVE_H),
                    band: (gx - 6.0, row_y, GROOVE_W + 12.0, LEVEL_H),
                    kind: *kind,
                    vertical: false,
                });
                if state.mute_enabled {
                    let device = match kind {
                        SliderKind::Volume => Device::Output,
                        SliderKind::Mic => Device::Mic,
                        SliderKind::Brightness => continue,
                    };
                    plan.items.push(ControlItem {
                        rect: (PAD, row_y + 2.0, ICON_BTN, ICON_BTN),
                        target: ControlTarget::Mute { device },
                    });
                }
            }
        }
        Panel::Notifications => {
            let center = model.notif_center.as_ref();
            let mut y = NOTES_TOP;
            if center.is_some() {
                plan.items.push(ControlItem { rect: DND_SWITCH, target: ControlTarget::Dnd });
                if center.is_some_and(|center| !center.rows.is_empty()) {
                    plan.items.push(ControlItem { rect: CLEAR_ALL, target: ControlTarget::Clear });
                }
                y = NOTES_TOP + HEADER_H + LIST_GAP;
            }
            let rows = center.map_or(0, |center| center.rows.len()).min(MAX_ROWS);
            if rows == 0 {
                plan.cards.push(ControlCard { name: "empty", rect: (NOTES_LEFT, y, CARD_W, EMPTY_H) });
            } else {
                for index in 0..rows {
                    let card_y = y + index as f32 * (NOTE_CARD_H + LIST_GAP);
                    plan.cards.push(ControlCard { name: "note", rect: (NOTES_LEFT, card_y, CARD_W, NOTE_CARD_H) });
                    plan.items.push(ControlItem {
                        rect: (NOTES_LEFT, card_y, CARD_W, NOTE_CARD_H),
                        target: ControlTarget::Note { index },
                    });
                }
            }
        }
        Panel::Session => {
            // Six 56px buttons around the seal, reference ACTIONS order,
            // centered in the content width (the border band stays free).
            let bx = (SESSION_INNER - KEY) / 2.0;
            let mut y = 12.0;
            for (index, action) in SESSION_ACTIONS.into_iter().enumerate() {
                if index == 3 {
                    plan.cards.push(ControlCard { name: "seal", rect: (bx, y, KEY, KEY) });
                    y += KEY + SESSION_GAP;
                }
                plan.items.push(ControlItem {
                    rect: (bx, y, KEY, KEY),
                    target: ControlTarget::Session(action),
                });
                y += KEY + SESSION_GAP;
            }
        }
        Panel::Osd => {
            // F16 S7: two vertical filled sliders, reference order —
            // speaker volume, then brightness (the mic row stays off,
            // the reference default). The columns always plan: an
            // unavailable sink still occupies its column (dimmed), and
            // the press band is the whole slider box (the reference
            // slider's own input area).
            for (index, kind) in
                [SliderKind::Volume, SliderKind::Brightness].into_iter().enumerate()
            {
                let y = OSD_PAD + index as f32 * (OSD_SLIDER.1 + OSD_GAP);
                plan.sliders.push(ControlSlider {
                    groove: (OSD_PAD, y, OSD_SLIDER.0, OSD_SLIDER.1),
                    band: (OSD_PAD, y, OSD_SLIDER.0, OSD_SLIDER.1),
                    kind,
                    vertical: true,
                });
            }
        }
    }
    plan
}

fn offset_rect(rect: Rect, dx: f32) -> Rect {
    (rect.0 + dx, rect.1, rect.2, rect.3)
}

pub fn paint_controls(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    config: &BarConfig,
    panel: Panel,
    hole: PanelHole,
    scale: f32,
) -> ControlsLayout {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let plan = plan_page(model, panel);
    let palette = ControlsPalette::of(config);
    let (width, height) = (pixmap.width(), pixmap.height());
    let layout = ControlsLayout {
        hole: (hole.from, 0.0, hole.to - hole.from, hole.depth),
        items: plan
            .items
            .iter()
            .map(|item| ControlItem { rect: offset_rect(item.rect, hole.from), target: item.target.clone() })
            .collect(),
        cards: plan
            .cards
            .iter()
            .map(|card| ControlCard { name: card.name, rect: offset_rect(card.rect, hole.from) })
            .collect(),
        sliders: plan
            .sliders
            .iter()
            .map(|slider| ControlSlider {
                groove: offset_rect(slider.groove, hole.from),
                band: offset_rect(slider.band, hole.from),
                kind: slider.kind,
                vertical: slider.vertical,
            })
            .collect(),
    };

    // The clip: the shown panel box, square at the screen edge and
    // rounded into the body along the far side (the frame's drawer
    // radius, the dashboard's convention). Everything below paints
    // through this mask, so a mid-animation page never leaves the box.
    let radius = config.document.desktop.frame.drawer_radius as f32;
    let Some(mut mask) = tiny_skia::Mask::new(width, height) else {
        return layout;
    };
    let Some(path) = box_path(
        hole.from * scale,
        0.0,
        (hole.to - hole.from).max(0.0) * scale,
        hole.depth.max(0.0) * scale,
        radius * scale,
    ) else {
        return layout;
    };
    // fill_path REPLACES the mask buffer with the path's coverage (the
    // dashboard's rule).
    mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());

    let mut page = Page {
        pixmap,
        engine,
        mask: &mask,
        palette: &palette,
        ox: hole.from,
        wall: hole.to,
        s: scale,
        clip: hole.depth.max(0.0) * scale,
    };
    match panel {
        Panel::Controls => draw_controls_page(&mut page, config, model),
        Panel::Notifications => draw_notifications_page(&mut page, config, model),
        Panel::Session => draw_session_page(&mut page, config),
        Panel::Osd => draw_osd_page(&mut page, config, model),
    }
    layout
}

/// F16 S7: the OSD page — two vertical filled sliders (speaker volume,
/// then brightness; the reference's mic row stays off by default), the
/// same state seams as the level rows.
fn draw_osd_page(p: &mut Page, config: &BarConfig, model: &BarModel) {
    for (index, (kind, state)) in [
        (SliderKind::Volume, volume_level(model)),
        (SliderKind::Brightness, brightness_level(model)),
    ]
    .into_iter()
    .enumerate()
    {
        let y = OSD_PAD + index as f32 * (OSD_SLIDER.1 + OSD_GAP);
        draw_vertical_filled_slider(p, config, kind, state, OSD_PAD, y, OSD_SLIDER.0, OSD_SLIDER.1);
    }
}

/// One vertical filled slider (the reference `FilledSlider`, vertical):
/// the full-round track, the fill rising from the bottom to the value,
/// and the handle disc riding the fill's top with the level icon. A
/// control without a trustworthy value draws a bare dimmed track —
/// never an invented fill, handle or icon (the F10 rows' rule).
fn draw_vertical_filled_slider(
    p: &mut Page,
    config: &BarConfig,
    kind: SliderKind,
    state: LevelState,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) {
    let radius = w / 2.0;
    let track = if state.fraction.is_some() { rgba(p.palette.pill) } else { dimmed(p.palette.pill) };
    p.fill_rounded(x, y, w, h, radius, track);
    let Some(fraction) = state.fraction else { return };
    let fill_h = h * fraction.clamp(0.0, 1.0);
    if fill_h > 0.5 {
        p.fill_rounded(
            x,
            y + h - fill_h,
            w,
            fill_h,
            radius.min(fill_h / 2.0),
            rgba(p.palette.accent),
        );
    }
    let cy = y + h - fill_h;
    // The disc rides the fill's top in full ink so it reads against both
    // the pill track and the cinnabar fill (the reference's dark handle
    // on its lighter secondary fill).
    p.fill_circle(x + w / 2.0, cy, 12.0, rgba(p.palette.ink));
    // The icon rides the disc in the paper tone (the reference's
    // inverse-on-surface slot).
    draw_level_icon(p, kind, x + w / 2.0, cy, state.muted, Some(fraction), rgba(config.theme.bg));
}

// --- painting -----------------------------------------------------------

/// One panel page's painter: every coordinate is page-local logical px
/// and this type maps it into the pixmap (device px) through the hole's
/// origin, the scale and the hole clip mask (the dashboard's `Page`).
struct Page<'a> {
    pixmap: &'a mut tiny_skia::Pixmap,
    engine: &'a mut TextEngine,
    mask: &'a tiny_skia::Mask,
    palette: &'a ControlsPalette,
    /// The page origin inside the pixmap (logical px): the hole's left.
    ox: f32,
    /// The hole's right wall (logical px): unmasked painters stop here.
    wall: f32,
    /// Logical → device scale.
    s: f32,
    /// The clip's bottom edge in device px: the shown depth.
    clip: f32,
}

impl<'a> Page<'a> {
    fn dx(&self, x: f32) -> f32 {
        (self.ox + x) * self.s
    }

    fn dy(&self, y: f32) -> f32 {
        y * self.s
    }

    fn fill_rounded(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: [u8; 4]) {
        if let Some(path) = rounded_rect(self.dx(x), self.dy(y), w * self.s, h * self.s, r * self.s) {
            self.pixmap.fill_path(
                &path,
                &solid_paint(color),
                tiny_skia::FillRule::Winding,
                tiny_skia::Transform::identity(),
                Some(self.mask),
            );
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: [u8; 4]) {
        let mut pb = PathBuilder::new();
        pb.push_circle(self.dx(cx), self.dy(cy), r * self.s);
        if let Some(path) = pb.finish() {
            self.pixmap.fill_path(
                &path,
                &solid_paint(color),
                tiny_skia::FillRule::Winding,
                tiny_skia::Transform::identity(),
                Some(self.mask),
            );
        }
    }

    /// One disc with a hole: outer and inner circles under the even-odd
    /// rule — the crescent moon's shape.
    fn fill_crescent(&mut self, cx: f32, cy: f32, outer: f32, ix: f32, iy: f32, inner: f32, color: [u8; 4]) {
        let mut pb = PathBuilder::new();
        pb.push_circle(self.dx(cx), self.dy(cy), outer * self.s);
        pb.push_circle(self.dx(ix), self.dy(iy), inner * self.s);
        if let Some(path) = pb.finish() {
            self.pixmap.fill_path(
                &path,
                &solid_paint(color),
                tiny_skia::FillRule::EvenOdd,
                tiny_skia::Transform::identity(),
                Some(self.mask),
            );
        }
    }

    fn stroke_arc(&mut self, cx: f32, cy: f32, r: f32, start: f32, end: f32, width: f32, color: [u8; 4]) {
        let steps = (((end - start).abs() / 8.0).ceil() as usize).max(2);
        let pts: Vec<(f32, f32)> = (0..=steps)
            .map(|i| {
                let t = start + (end - start) * (i as f32 / steps as f32);
                let rad = t.to_radians();
                (cx + r * rad.cos(), cy + r * rad.sin())
            })
            .collect();
        self.stroke_polyline(&pts, width, color);
    }

    fn stroke_polyline(&mut self, pts: &[(f32, f32)], width: f32, color: [u8; 4]) {
        if pts.len() < 2 {
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(self.dx(pts[0].0), self.dy(pts[0].1));
        for p in &pts[1..] {
            pb.line_to(self.dx(p.0), self.dy(p.1));
        }
        if let Some(path) = pb.finish() {
            let stroke = tiny_skia::Stroke {
                width: width * self.s,
                line_cap: tiny_skia::LineCap::Round,
                line_join: tiny_skia::LineJoin::Round,
                ..tiny_skia::Stroke::default()
            };
            self.pixmap.stroke_path(
                &path,
                &solid_paint(color),
                &stroke,
                tiny_skia::Transform::identity(),
                Some(self.mask),
            );
        }
    }

    /// Fills one closed polygon through the clip mask.
    fn fill_polygon(&mut self, pts: &[(f32, f32)], color: [u8; 4]) {
        if pts.len() < 3 {
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(self.dx(pts[0].0), self.dy(pts[0].1));
        for p in &pts[1..] {
            pb.line_to(self.dx(p.0), self.dy(p.1));
        }
        pb.close();
        if let Some(path) = pb.finish() {
            self.pixmap.fill_path(
                &path,
                &solid_paint(color),
                tiny_skia::FillRule::Winding,
                tiny_skia::Transform::identity(),
                Some(self.mask),
            );
        }
    }

    /// Text with its line box top at (`x`, `y`) page-local. Lines fully
    /// inside the box draw straight through the engine; lines the box
    /// cuts rasterize into a scratch canvas and blit only their inside
    /// pixels (the dashboard's rule).
    fn text(&mut self, text: &str, x: f32, y: f32, spec: TextSpec, color: [u8; 4]) {
        let tx = self.dx(x);
        let ty = self.dy(y);
        let width = self.engine.measure(text, spec, self.s);
        let line_h = spec.line_height * self.s;
        let (left, right) = (self.ox * self.s, self.wall * self.s);
        if tx >= left && tx + width <= right && ty + line_h <= self.clip {
            self.engine.draw_text(self.pixmap, text, tx, ty, spec, self.s, color);
            return;
        }
        if tx >= right || tx + width <= left || ty >= self.clip {
            return; // entirely outside the shown box
        }
        let scratch_w = (width.ceil() as u32 + 2).max(1);
        let scratch_h = (line_h.ceil() as u32 + 1).max(1);
        let Some(mut scratch) = tiny_skia::Pixmap::new(scratch_w, scratch_h) else { return };
        self.engine.draw_text(&mut scratch, text, 1.0, 0.0, spec, self.s, color);
        blit_rows(&scratch, self.pixmap, tx, ty, left, right, self.clip);
    }

    /// Text centered in a box, the dashboard's `centered`.
    fn centered(&mut self, text: &str, x: f32, box_w: f32, y: f32, spec: TextSpec, color: [u8; 4]) {
        let width = self.engine.measure(text, spec, self.s) / self.s;
        self.text(text, x + (box_w - width) / 2.0, y, spec, color);
    }

    /// Text right-aligned to `x_right`.
    fn right(&mut self, text: &str, x_right: f32, y: f32, spec: TextSpec, color: [u8; 4]) {
        let width = self.engine.measure(text, spec, self.s) / self.s;
        self.text(text, x_right - width, y, spec, color);
    }

    fn elide(&mut self, text: &str, spec: TextSpec, max: f32) -> String {
        fit_text(self.engine, text, spec, self.s, max)
    }

    /// One decoded bitmap fitted into the page-local box, centered,
    /// through the hole mask (the dashboard's `blit_fitted`): the toast
    /// avatar's and the resolved icon's draw path.
    fn blit_fitted(&mut self, art: &tiny_skia::Pixmap, x: f32, y: f32, w: f32, h: f32) {
        if art.width() == 0 || art.height() == 0 {
            return;
        }
        let box_w = w * self.s;
        let box_h = h * self.s;
        let scale = (box_w / art.width() as f32).min(box_h / art.height() as f32);
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let draw_w = art.width() as f32 * scale;
        let draw_h = art.height() as f32 * scale;
        let dx = (self.dx(x) + (box_w - draw_w) / 2.0).round();
        let dy = (self.dy(y) + (box_h - draw_h) / 2.0).round();
        let paint = tiny_skia::PixmapPaint {
            quality: tiny_skia::FilterQuality::Bilinear,
            ..tiny_skia::PixmapPaint::default()
        };
        let transform = tiny_skia::Transform::from_translate(dx, dy).pre_scale(scale, scale);
        self.pixmap.draw_pixmap(0, 0, art.as_ref(), &paint, transform, Some(self.mask));
    }
}

/// Elides `text` with a trailing ellipsis until it measures within `max`
/// at `scale` (the dashboard's `fit_text`).
fn fit_text(engine: &mut TextEngine, text: &str, spec: TextSpec, scale: f32, max: f32) -> String {
    if engine.measure(text, spec, scale) <= max {
        return text.to_string();
    }
    let limit = (max - 2.0).max(1.0);
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len().saturating_sub(2);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let candidate: String = chars[..mid].iter().collect();
        if engine.measure(&format!("{candidate}\u{2026}"), spec, scale) <= limit {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let prefix: String = chars[..lo].iter().collect();
    format!("{prefix}\u{2026}")
}

/// Blits `src`'s pixels over `dst` at (`dx`, `dy`), keeping only the
/// pixels inside the box `[x_min, x_max) × y < y_max` (device px) with
/// premultiplied-over blending — the clamped tail of a text line the
/// shown box cuts (the dashboard's `blit_rows`).
fn blit_rows(
    src: &tiny_skia::Pixmap,
    dst: &mut tiny_skia::Pixmap,
    dx: f32,
    dy: f32,
    x_min: f32,
    x_max: f32,
    y_max: f32,
) {
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let (dw, dh) = (dst.width() as i32, dst.height() as i32);
    let data = dst.data_mut();
    for row in 0..sh {
        let y = dy as i32 + row;
        if y < 0 || y >= dh || (y as f32) >= y_max {
            continue;
        }
        for col in 0..sw {
            let x = dx as i32 + col;
            if x < 0 || x >= dw || (x as f32) < x_min || (x as f32) >= x_max {
                continue;
            }
            let at = (y as usize * dw as usize + x as usize) * 4;
            let (dr, dg, db, da) = (data[at], data[at + 1], data[at + 2], data[at + 3]);
            let sp = src.pixel(col as u32, row as u32).map(|p| p.demultiply());
            let Some(sp) = sp else { continue };
            // Straight-alpha source over premultiplied destination,
            // re-premultiplied: the canvas convention.
            let sa = sp.alpha() as u32;
            let out_a = sa + da as u32 * (255 - sa) / 255;
            if out_a == 0 {
                continue;
            }
            let mix = |s: u8, d: u8| -> u8 {
                ((s as u32 * sa + d as u32 * (255 - sa) * da as u32 / 255) / out_a.max(1)).min(255)
                    as u8
            };
            data[at] = mix(sp.red(), dr);
            data[at + 1] = mix(sp.green(), dg);
            data[at + 2] = mix(sp.blue(), db);
            data[at + 3] = out_a.min(255) as u8;
        }
    }
}

/// The shown panel box as one closed path: square at the screen edge,
/// rounded into the body along the far side (the dashboard's `box_path`).
fn box_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.min(w * 0.5).min(h * 0.5);
    const K: f32 = 0.552_284_75;
    let mut pb = PathBuilder::new();
    if r <= 0.01 {
        if let Some(rect) = tiny_skia::Rect::from_xywh(x, y, w, h) {
            pb.push_rect(rect);
        }
        return pb.finish();
    }
    let k = r * (1.0 - K);
    pb.move_to(x, y);
    pb.line_to(x + w, y);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - k, x + w - k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + k, y + h, x, y + h - k, x, y + h - r);
    pb.close();
    pb.finish()
}

fn solid_paint(color: [u8; 4]) -> tiny_skia::Paint<'static> {
    tiny_skia::Paint {
        shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..tiny_skia::Paint::default()
    }
}

// ---------------------------------------------------------------- controls

/// The level rows: pill icon buttons (18px glyph), the pill groove with
/// its UMBER fill and ACCENT_DEEP handle, and the right-aligned percent —
/// all only when the model carries a real value.
fn draw_controls_page(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let sans13 = sans_spec(config, 13.0);
    for (index, (kind, state)) in levels(model).into_iter().enumerate() {
        let row_y = PAD + index as f32 * (LEVEL_H + SECTION_GAP);
        let cy = row_y + LEVEL_H / 2.0;
        // The icon button: pill disc, ink glyph; a control without a
        // trustworthy mute state draws dimmed (the F10 rows' rule).
        let live = matches!(kind, SliderKind::Volume | SliderKind::Mic) && state.mute_enabled;
        let tint = if live { rgba(p.palette.ink) } else { dimmed(p.palette.ink) };
        p.fill_rounded(PAD, row_y + 2.0, ICON_BTN, ICON_BTN, ICON_BTN_RADIUS, rgba(p.palette.pill));
        draw_level_icon(p, kind, PAD + ICON_BTN / 2.0, cy, state.muted, state.fraction, tint);
        // The groove: always drawn, honest only when a value exists.
        let (gx, gy, gw) = (PAD + ICON_BTN + LEVEL_GAP, row_y + 12.0, GROOVE_W);
        p.fill_rounded(gx, gy, gw, GROOVE_H, GROOVE_RADIUS, rgba(p.palette.pill));
        if let Some(fraction) = state.fraction {
            if fraction > 0.0 {
                p.fill_rounded(gx, gy, gw * fraction, GROOVE_H, GROOVE_RADIUS, rgba(p.palette.umber));
            }
            let handle_cx = gx + gw * fraction;
            p.fill_circle(handle_cx, gy + GROOVE_H / 2.0, HANDLE / 2.0, rgba(p.palette.accent_deep));
        }
        if let Some(label) = state.label {
            let baseline = row_y + (LEVEL_H - line_height(13.0)) / 2.0;
            p.right(&label, PAD + INNER, baseline, sans13, rgba(p.palette.muted));
        }
    }
}

/// The level rows' 18px hand-drawn glyphs: speaker cone with its wave
/// bands (the reference's 34/67 bands, a cross when muted or silent),
/// the mic capsule with its stand, and the brightness sun.
fn draw_level_icon(
    p: &mut Page,
    kind: SliderKind,
    cx: f32,
    cy: f32,
    muted: Option<bool>,
    fraction: Option<f32>,
    color: [u8; 4],
) {
    match kind {
        SliderKind::Volume => {
            p.fill_polygon(
                &[
                    (cx - 8.0, cy - 3.0),
                    (cx - 3.5, cy - 3.0),
                    (cx + 1.0, cy - 7.0),
                    (cx + 1.0, cy + 7.0),
                    (cx - 3.5, cy + 3.0),
                    (cx - 8.0, cy + 3.0),
                ],
                color,
            );
            let silent = muted.unwrap_or(false) || fraction.is_none_or(|f| f <= 0.0);
            if silent {
                // The muted cross over the wave area.
                p.stroke_polyline(&[(cx + 3.0, cy - 3.0), (cx + 7.5, cy + 3.0)], 1.6, color);
                p.stroke_polyline(&[(cx + 3.0, cy + 3.0), (cx + 7.5, cy - 3.0)], 1.6, color);
            } else {
                let waves = match fraction.unwrap_or(0.0) {
                    f if f < 0.34 => 1,
                    f if f < 0.67 => 2,
                    _ => 3,
                };
                for i in 0..waves {
                    let r = 3.5 + i as f32 * 2.5;
                    p.stroke_arc(cx + 2.5, cy, r, -55.0, 55.0, 1.6, color);
                }
            }
        }
        SliderKind::Mic => {
            p.fill_rounded(cx - 3.5, cy - 7.5, 7.0, 12.0, 3.5, color);
            p.stroke_arc(cx, cy + 2.0, 6.5, 20.0, 160.0, 1.6, color);
            p.stroke_polyline(&[(cx, cy + 8.5), (cx, cy + 7.0)], 1.6, color);
            if muted.unwrap_or(false) {
                // The muted cross over the capsule.
                p.stroke_polyline(&[(cx - 5.0, cy - 5.0), (cx + 5.0, cy + 5.0)], 1.6, color);
                p.stroke_polyline(&[(cx - 5.0, cy + 5.0), (cx + 5.0, cy - 5.0)], 1.6, color);
            }
        }
        SliderKind::Brightness => {
            p.fill_circle(cx, cy, 4.0, color);
            for step in 0..8 {
                let angle = step as f32 * 45.0_f32.to_radians();
                let (dx, dy) = (angle.cos(), angle.sin());
                p.stroke_polyline(
                    &[(cx + dx * 6.0, cy + dy * 6.0), (cx + dx * 8.5, cy + dy * 8.5)],
                    1.6,
                    color,
                );
            }
        }
    }
}

// ---------------------------------------------------------- notifications

/// The corner: the center header (title, count, Silent switch, Clear
/// all) when open, then the note cards over the model's rows — or the
/// reference's own empty card.
fn draw_notifications_page(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let center = model.notif_center.as_ref();
    let mut y = NOTES_TOP;
    if let Some(center) = center {
        let sans145 = sans_spec(config, 14.5);
        let sans14 = sans_spec(config, 14.0);
        let sans13 = sans_spec(config, 13.0);
        // Title, then the live count right after it.
        p.text("Notifications", NOTES_LEFT + 4.0, 25.0, sans145, rgba(p.palette.ink));
        if !center.rows.is_empty() {
            let title_w = p.engine.measure("Notifications", sans145, p.s) / p.s;
            let count = center.rows.len().to_string();
            p.text(&count, NOTES_LEFT + 4.0 + title_w + 6.0, 26.0, sans14, rgba(p.palette.muted));
        }
        // Silent + the DND switch, then Clear all at the right edge.
        p.right("Silent", DND_SWITCH.0 - 8.0, 26.0, sans14, rgba(p.palette.muted));
        p.fill_rounded(DND_SWITCH.0, DND_SWITCH.1, DND_SWITCH.2, DND_SWITCH.3, 12.0, rgba(if center.dnd { p.palette.accent } else { p.palette.pill }));
        let knob_x = DND_SWITCH.0 + if center.dnd { 23.0 } else { 5.0 };
        p.fill_circle(knob_x + 8.0, DND_SWITCH.1 + 12.0, 8.0, rgba(if center.dnd { p.palette.on_accent } else { p.palette.muted }));
        if !center.rows.is_empty() {
            p.centered(
                "Clear all",
                CLEAR_ALL.0,
                CLEAR_ALL.2,
                CLEAR_ALL.1 + (CLEAR_ALL.3 - line_height(13.0)) / 2.0,
                sans13,
                rgba(p.palette.ink),
            );
        }
        y = NOTES_TOP + HEADER_H + LIST_GAP;
    }
    let Some(center) = center else {
        // No center model: the empty card is all there is to show.
        draw_empty_card(p, config, y);
        return;
    };
    if center.rows.is_empty() {
        draw_empty_card(p, config, y);
        return;
    }
    let sans135 = sans_spec(config, 13.5);
    let sans125 = sans_spec(config, 12.5);
    let sans115 = sans_spec(config, 11.5);
    for (index, row) in center.rows.iter().take(MAX_ROWS).enumerate() {
        let card_y = y + index as f32 * (NOTE_CARD_H + LIST_GAP);
        p.fill_rounded(NOTES_LEFT, card_y, CARD_W, NOTE_CARD_H, CARD_RADIUS, rgba(p.palette.card));
        // The icon disc with the bell fallback (no image in the row
        // model yet).
        let disc_cx = NOTES_LEFT + 12.0 + 17.0;
        let disc_cy = card_y + 12.0 + 17.0;
        p.fill_circle(disc_cx, disc_cy, 17.0, rgba(p.palette.pill));
        draw_bell(p, disc_cx, disc_cy, 18.0, rgba(p.palette.ink));
        // Summary · relative time on one line, the detail under it — the
        // model's own strings, elided into the card's content column.
        let text_x = NOTES_LEFT + 12.0 + 34.0 + 10.0;
        let max_w = NOTES_LEFT + CARD_W - 12.0 - text_x;
        let summary_y = card_y + 12.5;
        let when_w = p.engine.measure(&format!("\u{2022}  {}", row.when), sans115, p.s) / p.s;
        let summary = p.elide(&row.summary, sans135, (max_w - when_w - 5.0).max(20.0));
        let summary_w = p.engine.measure(&summary, sans135, p.s) / p.s;
        p.text(&summary, text_x, summary_y, sans135, rgba(p.palette.ink));
        p.text(
            &format!("\u{2022}  {}", row.when),
            text_x + summary_w + 5.0,
            summary_y + 1.5,
            sans115,
            rgba(p.palette.muted),
        );
        let detail = p.elide(&row.detail, sans125, max_w);
        p.text(&detail, text_x, summary_y + line_height(13.5) + 2.0, sans125, rgba(p.palette.muted));
    }
}

/// The reference's own empty look: a 48px card with the bell and
/// "No notifications".
fn draw_empty_card(p: &mut Page, config: &BarConfig, y: f32) {
    let sans14 = sans_spec(config, 14.0);
    p.fill_rounded(NOTES_LEFT, y, CARD_W, EMPTY_H, CARD_RADIUS, rgba(p.palette.card));
    draw_bell(p, NOTES_LEFT + 20.0, y + EMPTY_H / 2.0, 16.0, rgba(p.palette.muted));
    p.text(
        "No notifications",
        NOTES_LEFT + 38.0,
        y + (EMPTY_H - line_height(14.0)) / 2.0,
        sans14,
        rgba(p.palette.muted),
    );
}

/// The bell glyph (dome, rim, clapper), the notification icon.
fn draw_bell(p: &mut Page, cx: f32, cy: f32, size: f32, color: [u8; 4]) {
    let r = size * 0.36;
    p.stroke_arc(cx, cy - 1.0, r, 180.0, 360.0, 1.6, color);
    p.stroke_polyline(
        &[(cx - r, cy - 1.0), (cx - r, cy + 2.0), (cx + r, cy + 2.0), (cx + r, cy - 1.0)],
        1.6,
        color,
    );
    p.fill_circle(cx, cy + r + 2.0, 1.3, color);
    p.stroke_polyline(&[(cx, cy - r - 1.0), (cx, cy - r - 2.5)], 1.6, color);
}

// ------------------------------------------------- toasts (F17 T14, S19)

/// One toast row the model carries for the frame's popup stack — the
/// daemon's visible notification in the panel's own card terms. The
/// stack paints the SAME card style as the notification center's rows
/// (the S19 rule: the popups look like the panel), with the body
/// wrapped where the center elides.
#[derive(Clone, Debug, PartialEq)]
pub struct ToastRow {
    pub id: u32,
    /// The header line: the app name, falling back to the summary.
    pub app_name: String,
    pub summary: String,
    /// The body, wrapped with bounds at the draw.
    pub body: String,
    pub urgency: notifications::Urgency,
    /// The decoded image hint, when the sender provided one (bounded:
    /// at most 48px per side, the daemon's own rule).
    pub image: Option<std::sync::Arc<notifications::NotifImage>>,
    /// The icon name to resolve (the app icon, else the app name).
    pub icon_name: String,
}

impl ToastRow {
    /// The model row for one notification: the daemon's terms, verbatim.
    pub fn of(notification: &notifications::Notification) -> Self {
        Self {
            id: notification.id,
            app_name: if notification.app_name.is_empty() {
                notification.summary.clone()
            } else {
                notification.app_name.clone()
            },
            summary: notification.summary.clone(),
            body: notification.body.clone(),
            urgency: notification.urgency,
            image: notification.image.clone(),
            icon_name: notification.icon_name().to_string(),
        }
    }
}

/// The toast stack's boot depth: the corner's top padding + one note
/// card + the reference's 16px margin — the pinned value the boot
/// replans use until the draw re-measures the wrapped rows.
pub fn toasts_boot_depth() -> f32 {
    NOTES_TOP + NOTE_CARD_H + NOTES_MARGIN
}

/// The content column's width inside a toast card: the card less the
/// 12px paddings, the 34px icon disc and the 10px gap (the panel row's
/// own text column, widened by the second wrap line's rule).
const TOAST_TEXT_W: f32 = CARD_W - 12.0 - 34.0 - 10.0 - 12.0;

/// The body's bound: at most two wrapped lines in the card.
const TOAST_BODY_LINES: usize = 2;

/// The body wrapped into the content column, bounded: paragraphs split
/// on newlines, words wrapped to `TOAST_TEXT_W`, and everything past
/// two lines folded into the second line's ellipsis.
fn toast_body_lines(
    engine: &mut TextEngine,
    config: &BarConfig,
    row: &ToastRow,
    scale: f32,
) -> Vec<String> {
    if row.body.trim().is_empty() {
        return Vec::new();
    }
    let sans125 = sans_spec(config, 12.5);
    let mut lines =
        super::wrap_text(engine, row.body.trim(), TOAST_TEXT_W, sans125, scale);
    lines.retain(|line| !line.is_empty());
    if lines.len() <= TOAST_BODY_LINES {
        return lines;
    }
    let mut bounded: Vec<String> = lines[..TOAST_BODY_LINES].to_vec();
    if let Some(last) = bounded.last_mut() {
        *last = fit_text(engine, last, sans125, scale, TOAST_TEXT_W);
    }
    bounded
}

/// One card's wrapped height: the panel card's 12px paddings over
/// max(icon disc, summary line + the wrapped body) — a body-less card
/// is exactly the center's 58px note card.
fn toast_card_height(engine: &mut TextEngine, config: &BarConfig, row: &ToastRow, scale: f32) -> f32 {
    let lines = toast_body_lines(engine, config, row, scale);
    let text = line_height(13.5)
        + if lines.is_empty() {
            0.0
        } else {
            2.0 + lines.len() as f32 * line_height(12.5)
        };
    12.0 + text.max(34.0) + 12.0
}

/// The toast stack's measured depth: the corner's own padding, the rows
/// at their wrapped heights, the list gap and the reference margin.
pub fn measure_toasts(engine: &mut TextEngine, config: &BarConfig, rows: &[ToastRow]) -> f32 {
    if rows.is_empty() {
        return 0.0;
    }
    let mut height = NOTES_TOP;
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            height += LIST_GAP;
        }
        height += toast_card_height(engine, config, row, 1.0);
    }
    height + NOTES_MARGIN
}

/// Paints the toast stack into `pixmap` (device px) clipped to the shown
/// `hole`, and returns the strip-local card rects keyed by notification
/// id — the published press layout, fail-closed like every page.
pub fn paint_toasts(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    rows: &[ToastRow],
    config: &BarConfig,
    hole: PanelHole,
    scale: f32,
) -> Vec<(u32, Rect)> {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let palette = ControlsPalette::of(config);
    let (width, height) = (pixmap.width(), pixmap.height());
    // The clip: the shown toast box, square at the screen edge and
    // rounded into the body along the far side (paint_controls' rule).
    let radius = config.document.desktop.frame.drawer_radius as f32;
    let Some(mut mask) = tiny_skia::Mask::new(width, height) else {
        return Vec::new();
    };
    let Some(path) = box_path(
        hole.from * scale,
        0.0,
        (hole.to - hole.from).max(0.0) * scale,
        hole.depth.max(0.0) * scale,
        radius * scale,
    ) else {
        return Vec::new();
    };
    mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());

    let sans135 = sans_spec(config, 13.5);
    let sans125 = sans_spec(config, 12.5);
    let sans115 = sans_spec(config, 11.5);
    let mut page = Page {
        pixmap,
        engine,
        mask: &mask,
        palette: &palette,
        ox: hole.from,
        wall: hole.to,
        s: scale,
        clip: hole.depth.max(0.0) * scale,
    };
    let mut cards = Vec::with_capacity(rows.len());
    let mut y = NOTES_TOP;
    for row in rows {
        let card_h = toast_card_height(page.engine, config, row, scale);
        let body_lines = toast_body_lines(page.engine, config, row, scale);
        // The card: the center note card's exact style, the critical's
        // accent-disc tint the only urgency mark (the expiry's twin).
        let critical = row.urgency == notifications::Urgency::Critical;
        page.fill_rounded(NOTES_LEFT, y, CARD_W, card_h, CARD_RADIUS, rgba(palette.card));
        let disc_cx = NOTES_LEFT + 12.0 + 17.0;
        let disc_cy = y + 12.0 + 17.0;
        page.fill_circle(disc_cx, disc_cy, 17.0, rgba(if critical { palette.accent } else { palette.pill }));
        let glyph = rgba(if critical { palette.on_accent } else { palette.ink });
        // The avatar: the decoded image, else the theme icon, else the
        // bell (the center rows' own fallback chain, images added).
        let mut drew_avatar = false;
        if let Some(image) = &row.image {
            if let Some(avatar) = toast_avatar_pixmap(image) {
                page.blit_fitted(&avatar, NOTES_LEFT + 12.0, y + 12.0, 34.0, 34.0);
                drew_avatar = true;
            }
        }
        if !drew_avatar {
            if let Some(icon) = crate::icons::resolve(&[], &row.icon_name, 34) {
                page.blit_fitted(&icon, NOTES_LEFT + 12.0, y + 12.0, 34.0, 34.0);
                drew_avatar = true;
            }
        }
        if !drew_avatar {
            draw_bell(&mut page, disc_cx, disc_cy, 18.0, glyph);
        }
        // The header line: summary ink, the app name muted on its right
        // (the center's summary · time line, the app name in time's
        // place — the toast says who spoke, not when).
        let text_x = NOTES_LEFT + 12.0 + 34.0 + 10.0;
        let summary = page.elide(&row.summary, sans135, TOAST_TEXT_W);
        let summary_w = page.engine.measure(&summary, sans135, scale) / scale;
        page.text(&summary, text_x, y + 12.5, sans135, rgba(palette.ink));
        let app = page.elide(&row.app_name, sans115, (TOAST_TEXT_W - summary_w - 5.0).max(20.0));
        page.text(&app, text_x + summary_w + 5.0, y + 14.0, sans115, rgba(palette.muted));
        // The body: wrapped with bounds (the center elides; the toast
        // wraps — S19's readable popup).
        let mut line_y = y + 12.5 + line_height(13.5) + 2.0;
        for line in &body_lines {
            page.text(line, text_x, line_y, sans125, rgba(palette.muted));
            line_y += line_height(12.5);
        }
        cards.push((row.id, offset_rect((NOTES_LEFT, y, CARD_W, card_h), hole.from)));
        y += card_h + LIST_GAP;
    }
    cards
}

/// The decoded image hint as a paintable pixmap: straight RGBA into
/// tiny-skia's premultiplied buffer, scaled up to the 34px disc box at
/// integer-ish quality (the tray's draw convention).
fn toast_avatar_pixmap(image: &notifications::NotifImage) -> Option<tiny_skia::Pixmap> {
    let mut pixmap = tiny_skia::Pixmap::new(image.width, image.height)?;
    let data = pixmap.data_mut();
    for (target, source) in data.chunks_exact_mut(4).zip(image.rgba.chunks_exact(4)) {
        let [r, g, b, a] = [source[0], source[1], source[2], source[3]];
        let alpha = u32::from(a);
        target[0] = ((u32::from(r) * alpha + 127) / 255) as u8;
        target[1] = ((u32::from(g) * alpha + 127) / 255) as u8;
        target[2] = ((u32::from(b) * alpha + 127) / 255) as u8;
        target[3] = a;
    }
    Some(pixmap)
}

// -------------------------------------------------------------- session

/// The session menu: six card buttons around the name seal (three above,
/// three below), each with its 22px glyph.
fn draw_session_page(p: &mut Page, config: &BarConfig) {
    // The menu is all pinned geometry; the config rides for parity with
    // the other page painters.
    let _ = config;
    let bx = (SESSION_INNER - KEY) / 2.0;
    let mut y = 12.0;
    for (index, action) in SESSION_ACTIONS.into_iter().enumerate() {
        if index == 3 {
            draw_seal(p, bx, y, KEY);
            y += KEY + SESSION_GAP;
        }
        p.fill_rounded(bx, y, KEY, KEY, 16.0, rgba(p.palette.card));
        draw_session_glyph(p, action, bx + KEY / 2.0, y + KEY / 2.0, rgba(p.palette.ink));
        y += KEY + SESSION_GAP;
    }
}

/// The session actions' 22px hand-drawn glyphs (the reference's themed
/// icons, restated deterministically).
fn draw_session_glyph(p: &mut Page, action: SessionAction, cx: f32, cy: f32, color: [u8; 4]) {
    match action {
        SessionAction::Lock => {
            // Shackle over a rounded body.
            p.stroke_arc(cx, cy - 2.5, 4.5, 180.0, 360.0, 1.8, color);
            p.fill_rounded(cx - 6.5, cy - 2.5, 13.0, 10.0, 2.5, color);
        }
        SessionAction::Logout => {
            // A door bracket with the arrow leaving through it.
            p.stroke_polyline(
                &[(cx + 2.0, cy - 7.0), (cx + 7.0, cy - 7.0), (cx + 7.0, cy + 7.0), (cx + 2.0, cy + 7.0)],
                1.8,
                color,
            );
            p.stroke_polyline(&[(cx - 7.0, cy), (cx + 2.0, cy)], 1.8, color);
            p.fill_polygon(&[(cx + 1.5, cy - 3.5), (cx + 6.5, cy), (cx + 1.5, cy + 3.5)], color);
        }
        SessionAction::PowerOff => {
            // The power ring with a top gap and its stem.
            p.stroke_arc(cx, cy + 1.5, 7.0, 40.0, 320.0, 1.8, color);
            p.stroke_polyline(&[(cx, cy - 8.0), (cx, cy - 1.0)], 1.8, color);
        }
        SessionAction::Suspend => {
            // The crescent moon: a disc with an offset bite.
            p.fill_crescent(cx, cy, 8.5, cx + 2.5, cy - 2.0, 5.5, color);
        }
        SessionAction::Hibernate => {
            // The snowflake: three crossing spokes.
            for step in 0..3 {
                let angle = step as f32 * 60.0_f32.to_radians();
                let (dx, dy) = (angle.cos(), angle.sin());
                p.stroke_polyline(
                    &[(cx - dx * 8.0, cy - dy * 8.0), (cx + dx * 8.0, cy + dy * 8.0)],
                    1.6,
                    color,
                );
            }
        }
        SessionAction::Reboot => {
            // The 300° restart ring with a filled arrowhead.
            p.stroke_arc(cx, cy, 7.5, -30.0, 270.0, 1.8, color);
            let rad = -30.0_f32.to_radians();
            let (px_, py_) = (cx + 7.5 * rad.cos(), cy + 7.5 * rad.sin());
            p.fill_polygon(
                &[
                    (px_ - 2.0, py_ - 3.0),
                    (px_ + 4.5, py_ - 1.0),
                    (px_ - 1.0, py_ + 3.5),
                ],
                color,
            );
        }
    }
}

/// The cinnabar name seal, the stamp an ink painting is signed with (the
/// dashboard's seal convention; the reference rotates it -4°, the glyph
/// painter here rasterizes upright).
fn draw_seal(p: &mut Page, x: f32, y: f32, size: f32) {
    let pal = p.palette;
    let inset = (size * 0.08).round();
    let ring = (size / 48.0).max(1.0);
    let ring_color = Rgba::rgba(pal.on_accent.r, pal.on_accent.g, pal.on_accent.b, 140);
    p.fill_rounded(x, y, size, size, size * 0.14, rgba(pal.accent));
    p.fill_rounded(x + inset, y + inset, size - 2.0 * inset, size - 2.0 * inset, size * 0.08, rgba(ring_color));
    p.fill_rounded(
        x + inset + ring,
        y + inset + ring,
        size - 2.0 * (inset + ring),
        size - 2.0 * (inset + ring),
        size * 0.08,
        rgba(pal.accent),
    );
    let glyph_size = size * 0.58;
    let spec = TextSpec { family: "Noto Serif CJK JP", size: glyph_size, line_height: line_height(glyph_size) };
    p.centered(
        "\u{97f3}",
        x,
        size,
        y + (size - spec.line_height) / 2.0,
        spec,
        rgba(pal.on_accent),
    );
}

// =========================================================================
// Tests: pixel, geometry and press proofs against the pinned reference
// layout. The implementations above start as stubs so the RED run shows
// the intended failures, not compile noise.
// =========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioState, DeviceState};
    use crate::desktop::profile;
    use crate::render::{rgba, CenterRow, NotifCenterModel};

    fn config() -> BarConfig {
        let doc = profile::document().expect("the Ink preset parses");
        BarConfig::new(doc).expect("the preset resolves")
    }

    fn device(volume: f64, muted: bool) -> DeviceState {
        DeviceState {
            name: Some("test".into()),
            volume: Some(volume),
            muted,
            available: true,
            reason: None,
        }
    }

    fn audio() -> AudioState {
        AudioState { output: device(0.75, false), mic: device(0.5, true), ..Default::default() }
    }

    fn row(summary: &str, detail: &str, when: &str) -> CenterRow {
        CenterRow { summary: summary.into(), detail: detail.into(), when: when.into() }
    }

    fn toast_row(id: u32, summary: &str, body: &str) -> ToastRow {
        ToastRow {
            id,
            app_name: "Test App".into(),
            summary: summary.into(),
            body: body.into(),
            urgency: notifications::Urgency::Normal,
            image: None,
            icon_name: "dialog-information".into(),
        }
    }

    #[test]
    fn toasts_measure_the_panel_card_and_wrap_the_body_with_bounds() {
        let config = config();
        let mut engine = TextEngine::new();
        // A body-less toast is exactly the center's 58px note card, and
        // the stack is the corner's own paddings over the rows.
        let bare = toast_row(1, "Build finished", "");
        assert_eq!(toast_card_height(&mut engine, &config, &bare, 1.0), NOTE_CARD_H);
        assert_eq!(
            measure_toasts(&mut engine, &config, &[bare.clone()]),
            NOTES_TOP + NOTE_CARD_H + NOTES_MARGIN
        );
        // A long body wraps with bounds: at most two lines, each within
        // the content column, and the card deepens over the wrap.
        let long = "a fairly long notification body that should wrap inside the card bounds "
            .repeat(4);
        let wrapped = toast_row(2, "Build", &long);
        let lines = toast_body_lines(&mut engine, &config, &wrapped, 1.0);
        assert!(lines.len() <= TOAST_BODY_LINES, "bounded lines, got {}", lines.len());
        let sans125 = sans_spec(&config, 12.5);
        for line in &lines {
            assert!(
                engine.measure(line, sans125, 1.0) <= TOAST_TEXT_W + 4.0,
                "each wrapped line fits the column: {line:?}"
            );
        }
        let taller = toast_card_height(&mut engine, &config, &wrapped, 1.0);
        assert!(taller > NOTE_CARD_H, "the wrapped body deepens the card: {taller}");
        // An empty stack measures zero: no corner box, ever.
        assert_eq!(measure_toasts(&mut engine, &config, &[]), 0.0);
    }

    #[test]
    fn toast_paint_publishes_strip_local_card_presses() {
        let config = config();
        let mut engine = TextEngine::new();
        let rows = vec![toast_row(1, "one", ""), toast_row(2, "two", "a wrapped body line")];
        let depth = measure_toasts(&mut engine, &config, &rows);
        let mut pixmap = tiny_skia::Pixmap::new(500, 400).expect("pixmap");
        // The corner hole pinned to the pixmap's right side (the strip's
        // own convention: square at the screen edge).
        let hole = PanelHole { from: 500.0 - NOTES_WIDTH, to: 500.0, depth };
        let hits = paint_toasts(&mut pixmap, &mut engine, &rows, &config, hole, 1.0);
        assert_eq!(hits.len(), rows.len(), "one press rect per card");
        // Strip-local, the center card's own geometry.
        let (id0, rect0) = hits[0];
        assert_eq!(id0, 1);
        assert_eq!((rect0.0 - hole.from).round() as i32, NOTES_LEFT as i32);
        assert_eq!(rect0.1, NOTES_TOP);
        assert_eq!(rect0.2.round() as i32, CARD_W as i32);
        // The second card sits below the first at the list gap.
        let (_, rect1) = hits[1];
        assert!((rect1.1 - (NOTES_TOP + rect0.3 + LIST_GAP)).abs() < 1.0);
        // The painted pixels: a probe inside the first card's body drew
        // (the opaque card fill), a probe outside the cards (but inside
        // the hole) stays transparent — the page paints no paper.
        let inside = pixmap.pixel(((rect0.0 as usize) + 20).try_into().expect("u32"), ((rect0.1 as usize) + 20).try_into().expect("u32"));
        assert_eq!(inside.map(|p| p.alpha()), Some(255), "the card painted");
        let outside = pixmap.pixel(((hole.from as usize) + 2).try_into().expect("u32"), ((NOTES_TOP as usize) + 2).try_into().expect("u32"));
        assert_eq!(outside.map(|p| p.alpha()), Some(0), "outside the cards, no paint");
    }

    #[test]
    fn toast_avatar_pixmap_premultiplies_straight_rgba() {
        let image = notifications::NotifImage {
            width: 1,
            height: 1,
            rgba: vec![200, 100, 50, 128],
        };
        let pixmap = toast_avatar_pixmap(&image).expect("decoded");
        let pixel = pixmap.pixel(0, 0).expect("pixel");
        assert_eq!(pixel.alpha(), 128);
        assert_eq!(pixel.red(), ((200 * 128 + 127) / 255) as u8, "R premultiplied");
        assert_eq!(pixel.green(), ((100 * 128 + 127) / 255) as u8, "G premultiplied");
        assert_eq!(pixel.blue(), ((50 * 128 + 127) / 255) as u8, "B premultiplied");
    }

    /// Speaker at 75%, a muted mic at 50%, two center rows, 60% brightness
    /// — everything the panels can show from real state at once.
    fn full_model() -> BarModel {
        BarModel {
system: None,
            workspaces: Vec::new(),
            focused_app: String::new(),
            focused_app_title: String::new(),
            focused_app_icon: None,
            today: Some((2026, 12, 4)),
            notif_unseen: 0,
            notif_center: Some(NotifCenterModel {
                dnd: false,
                rows: vec![
                    row("Calendar", "calendar · Ink study at 18:00", "ahora"),
                    row("Music", "music · Rain on the Lake", "hace 5 min"),
                ],
            }),
            time_text: "10:30".into(),
            date_text: "vie 4 dic".into(),
            popup_open: false,
            brightness: 60.0,
            hover_hora: false,
            hover_button: None,
            tray: Vec::new(),
            audio: audio(),
            media: Vec::new(),
            media_art: None,
            spectrum: None,
            audio_mic_stale: false,
            audio_panel: None,
            output_bars: Vec::new(),
            settings: None,
            ..Default::default()
        }
    }

    fn bare_model() -> BarModel {
        let mut model = full_model();
        model.notif_center = None;
        model
    }

    fn px(pixmap: &tiny_skia::Pixmap, x: i32, y: i32) -> [u8; 4] {
        let c = pixmap.pixel(x as u32, y as u32).expect("in bounds").demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    fn count_where(rect: Rect, pixmap: &tiny_skia::Pixmap, pred: impl Fn([u8; 4]) -> bool) -> usize {
        let (x0, y0, w, h) = (rect.0.max(0.0) as u32, rect.1.max(0.0) as u32, rect.2 as u32, rect.3 as u32);
        let mut count = 0;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                if let Some(p) = pixmap.pixel(x, y) {
                    let p = p.demultiply();
                    if pred([p.red(), p.green(), p.blue(), p.alpha()]) {
                        count += 1;
                    }
                }
            }
        }
        count
    }

    /// Pixels within a channel tolerance of `target` — small antialiased
    /// text keeps few exact-color cores, so glyph proofs count near it.
    fn count_near(rect: Rect, pixmap: &tiny_skia::Pixmap, target: [u8; 4], tol: u8) -> usize {
        count_where(rect, pixmap, |p| {
            p[3] > 0
                && p[0].abs_diff(target[0]) <= tol
                && p[1].abs_diff(target[1]) <= tol
                && p[2].abs_diff(target[2]) <= tol
        })
    }

    fn token(config: &BarConfig, name: &str) -> [u8; 4] {
        let ctx = config.document.eval_context().ok();
        ctx.as_ref()
            .and_then(|ctx| ctx.token(name))
            .and_then(crate::config::Value::as_color)
            .map(super::super::rgba)
            .unwrap_or_else(|| panic!("the {name} token"))
    }

    /// Paints one panel page-local at scale 1 (the full measured box).
    fn paint_page(
        model: &BarModel,
        config: &BarConfig,
        panel: Panel,
    ) -> (tiny_skia::Pixmap, ControlsLayout) {
        let (w, h) = panel_size(model, panel);
        let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_controls(
            &mut pixmap,
            &mut engine,
            model,
            config,
            panel,
            PanelHole::full(w, h),
            1.0,
        );
        (pixmap, layout)
    }

    fn slider<'a>(layout: &'a ControlsLayout, kind: SliderKind) -> &'a ControlSlider {
        layout
            .sliders
            .iter()
            .find(|s| s.kind == kind)
            .unwrap_or_else(|| panic!("no {kind:?} slider"))
    }

    // -----------------------------------------------------------------
    // Controls page: the pinned level rows
    // -----------------------------------------------------------------

    #[test]
    fn level_rows_match_the_pinned_geometry() {
        let config = config();
        let model = full_model();
        let layout = layout_controls(&config, &model, Panel::Controls);
        // Rows top to bottom: volume, mic (a source is available),
        // brightness. Each level: 32px icon button at PAD, groove 220x12
        // at PAD + 32 + 10, y centered in the 36px row, 10px gaps.
        let expected_rows = [14.0, 62.0, 110.0];
        let expected_kinds = [SliderKind::Volume, SliderKind::Mic, SliderKind::Brightness];
        for (row_y, kind) in expected_rows.into_iter().zip(expected_kinds) {
            let s = slider(&layout, kind);
            assert_eq!(s.groove, (56.0, row_y + 12.0, 220.0, 12.0), "{kind:?} groove");
            // The band is the row: a 12px groove is no pointer target.
            assert_eq!(s.band, (50.0, row_y, 232.0, 36.0), "{kind:?} band");
        }
        // The speaker and mic icon buttons are mute hits; the brightness
        // icon draws without one (the reference's no-op press).
        assert_eq!(
            layout.hit_at(30.0, 32.0).map(|i| &i.target),
            Some(&ControlTarget::Mute { device: Device::Output })
        );
        assert_eq!(
            layout.hit_at(30.0, 80.0).map(|i| &i.target),
            Some(&ControlTarget::Mute { device: Device::Mic })
        );
        assert!(layout.hit_at(30.0, 128.0).is_none(), "brightness icon is display-only");
        // The measured page: PAD + 3 rows + 2 gaps + PAD.
        assert_eq!(controls_panel_height(&model), 14.0 + 3.0 * 36.0 + 2.0 * 12.0 + 14.0);
        assert_eq!(panel_size(&model, Panel::Controls), (340.0, 160.0));
    }

    #[test]
    fn mic_row_hides_without_a_source() {
        let config = config();
        let mut model = full_model();
        model.audio.mic = DeviceState::default();
        let layout = layout_controls(&config, &model, Panel::Controls);
        // Two rows: volume, brightness. The mic never draws or hits.
        assert!(layout.sliders.iter().all(|s| s.kind != SliderKind::Mic));
        assert!(!layout
            .items
            .iter()
            .any(|i| matches!(i.target, ControlTarget::Mute { device: Device::Mic })));
        assert_eq!(slider(&layout, SliderKind::Brightness).groove, (56.0, 74.0, 220.0, 12.0));
        assert_eq!(panel_size(&model, Panel::Controls), (340.0, 112.0));
    }

    #[test]
    fn volume_slider_binds_the_real_sink_state() {
        let config = config();
        let model = full_model(); // sink at 75% linear
        let (pixmap, layout) = paint_page(&model, &config, Panel::Controls);
        let groove = slider(&layout, SliderKind::Volume).groove;
        let umber = token(&config, "umber");
        let deep = token(&config, "accent_deep");
        // The fill runs to 75% of the groove and not beyond.
        let filled = count_where((groove.0, groove.1 - 1.0, groove.2 * 0.75 - 2.0, 14.0), &pixmap, |p| p == umber);
        assert!(filled > 100, "fill up to the sink volume, got {filled}");
        let past = count_where((groove.0 + groove.2 * 0.75 + 3.0, groove.1 - 1.0, groove.2 * 0.25 - 6.0, 14.0), &pixmap, |p| p == umber);
        assert_eq!(past, 0, "no fill past the value");
        // The handle rides the fill's end: an ACCENT_DEEP disc at x 221.
        let handle = px(&pixmap, 221, 32);
        assert_eq!(handle, deep, "the handle centers on the fill end");
        // The percentage label follows the OSD's linear*100 rule.
        let muted = rgba(config.theme.muted);
        let pct = count_near((286.0, 16.0, 40.0, 28.0), &pixmap, muted, 40);
        assert!(pct > 10, "the 75% label, got {pct}");
    }

    #[test]
    fn an_unavailable_sink_draws_a_bare_dimmed_groove() {
        let config = config();
        let mut model = full_model();
        model.audio.output = DeviceState::default();
        let (pixmap, layout) = paint_page(&model, &config, Panel::Controls);
        let groove = slider(&layout, SliderKind::Volume).groove;
        // The groove draws (PILL); nothing claims a value: no fill, no
        // handle, no percentage — the F10 panel's disabled rule.
        let pill = token(&config, "pill");
        assert!(count_where(groove, &pixmap, |p| p == pill) > 100, "the bare groove");
        assert_eq!(count_where(groove, &pixmap, |p| p == token(&config, "umber")), 0);
        assert_eq!(count_where((30.0, 20.0, 260.0, 24.0), &pixmap, |p| p == token(&config, "accent_deep")), 0);
        assert_eq!(count_where((280.0, 16.0, 46.0, 28.0), &pixmap, |p| p[3] > 0), 0, "no invented percent");
        // The icon button is no longer a mute hit.
        assert!(layout.hit_at(30.0, 32.0).is_none());
    }

    #[test]
    fn mic_slider_shows_the_model_and_keeps_the_stale_rule() {
        let config = config();
        let model = full_model(); // mic 50% muted
        let (pixmap, layout) = paint_page(&model, &config, Panel::Controls);
        let groove = slider(&layout, SliderKind::Mic).groove;
        let umber = token(&config, "umber");
        let filled = count_where((groove.0, groove.1 - 1.0, groove.2 * 0.5 - 2.0, 14.0), &pixmap, |p| p == umber);
        assert!(filled > 50, "fill up to the mic volume, got {filled}");
        // The muted mic's icon draws a mute claim (cross) — the F10 rows'
        // muted == Some(true) look.
        let ink = rgba(config.theme.fg);
        let icon = (14.0, 64.0, 32.0, 32.0);
        let muted_paint = count_where(icon, &pixmap, |p| p == ink);

        // A stale mic keeps its slider but loses the mute claim: the
        // icon's pixels change (no cross), and the press gates shut.
        let mut stale = full_model();
        stale.audio_mic_stale = true;
        let (pixmap2, _) = paint_page(&stale, &config, Panel::Controls);
        assert_ne!(
            count_where(icon, &pixmap2, |p| p == ink),
            muted_paint,
            "a stale mic draws no mute claim"
        );
    }

    #[test]
    fn brightness_slider_maps_the_gamma_range() {
        let config = config();
        let mut model = full_model();
        model.brightness = 60.0; // (60-20)/80 = 0.5 of the groove
        let (pixmap, layout) = paint_page(&model, &config, Panel::Controls);
        let groove = slider(&layout, SliderKind::Brightness).groove;
        let umber = token(&config, "umber");
        let filled = count_where((groove.0, groove.1 - 1.0, groove.2 * 0.5 - 2.0, 14.0), &pixmap, |p| p == umber);
        assert!(filled > 50, "fill up to the gamma value, got {filled}");
        // The fraction reads back from a pointer x, clamped at both ends.
        let mid = groove.0 + groove.2 * 0.5;
        let mid_y = groove.1 + groove.3 / 2.0;
        assert!(
            (layout.slider_value_at(SliderKind::Brightness, mid, mid_y).unwrap() - 0.5).abs() < 1e-6
        );
        assert_eq!(layout.slider_value_at(SliderKind::Brightness, groove.0 - 50.0, mid_y), Some(0.0));
        assert_eq!(layout.slider_value_at(SliderKind::Brightness, groove.0 + 400.0, mid_y), Some(1.0));
        // The row bands keep the sliders distinct: the same x lands on
        // the volume row up top and the brightness row below.
        assert_eq!(layout.slider_at(mid, 14.0).map(|s| s.kind), Some(SliderKind::Volume));
        assert_eq!(layout.slider_at(mid, 110.0).map(|s| s.kind), Some(SliderKind::Brightness));
        // The press value lands in the gamma rig's 20..=100 range.
        assert_eq!(brightness_press(0.5), 60.0);
        assert_eq!(brightness_press(0.0), 20.0);
        assert_eq!(brightness_press(1.0), 100.0);
        assert_eq!(brightness_press(2.0), 100.0);
        assert_eq!(brightness_press(-1.0), 20.0);
    }

    // -----------------------------------------------------------------
    // The press contract: existing command paths only
    // -----------------------------------------------------------------

    #[test]
    fn volume_press_sends_set_volume_only_when_available() {
        // The F10 drag-commit rule, verbatim.
        assert_eq!(
            volume_press(true, 0.5, Device::Output),
            Some(audio::AudioCommand::SetVolume(Device::Output, 0.5))
        );
        assert_eq!(
            volume_press(true, 0.5, Device::Mic),
            Some(audio::AudioCommand::SetVolume(Device::Mic, 0.5))
        );
        assert_eq!(volume_press(false, 0.5, Device::Output), None, "disabled never retries");
        // The fraction clamps; the backend clamps again.
        assert_eq!(
            volume_press(true, 2.0, Device::Output),
            Some(audio::AudioCommand::SetVolume(Device::Output, 1.0))
        );
        assert_eq!(
            volume_press(true, -1.0, Device::Output),
            Some(audio::AudioCommand::SetVolume(Device::Output, 0.0))
        );
    }

    #[test]
    fn mute_press_follows_the_f10_gating() {
        let live = device(0.5, false);
        assert_eq!(mute_press(&live, false, Device::Output), Some(audio::AudioCommand::ToggleMute(Device::Output)));
        let gone = DeviceState::default();
        assert_eq!(mute_press(&gone, false, Device::Output), None, "unavailable never retries");
        assert_eq!(mute_press(&gone, true, Device::Mic), None);
        // R1-1: a stale mic never retries a mute we cannot back.
        assert_eq!(mute_press(&live, true, Device::Mic), None);
        assert_eq!(mute_press(&live, false, Device::Mic), Some(audio::AudioCommand::ToggleMute(Device::Mic)));
    }

    #[test]
    fn dnd_press_sends_the_daemon_command() {
        assert_eq!(dnd_press(true), notifications::Command::SetDnd(false));
        assert_eq!(dnd_press(false), notifications::Command::SetDnd(true));
    }

    #[test]
    fn session_press_routes_through_the_existing_power_paths() {
        // The four arms `run_power_action` already routes.
        assert_eq!(session_command(SessionAction::Logout), Some(SessionCommand::Logout));
        assert_eq!(session_command(SessionAction::Suspend), Some(SessionCommand::Suspend));
        assert_eq!(session_command(SessionAction::Reboot), Some(SessionCommand::Reboot));
        assert_eq!(session_command(SessionAction::PowerOff), Some(SessionCommand::PowerOff));
        // Lock and Hibernate have no existing command path: inert.
        assert_eq!(session_command(SessionAction::Lock), None);
        assert_eq!(session_command(SessionAction::Hibernate), None);
        // The commands name the exact `run_power_action` arms.
        assert_eq!(SessionCommand::Logout.power_action(), 0);
        assert_eq!(SessionCommand::Suspend.power_action(), 1);
        assert_eq!(SessionCommand::Reboot.power_action(), 2);
        assert_eq!(SessionCommand::PowerOff.power_action(), 3);
    }

    // -----------------------------------------------------------------
    // Notifications corner: the center model, clear actions, empty look
    // -----------------------------------------------------------------

    #[test]
    fn notification_cards_bind_the_center_model() {
        let config = config();
        let model = full_model(); // two rows
        let layout = layout_controls(&config, &model, Panel::Notifications);
        // Cards at the pinned pitch: 18 top + 32 header + 8 gap, 58+8.
        let expected = [
            (14.0, 58.0, 338.0, 58.0),
            (14.0, 124.0, 338.0, 58.0),
        ];
        let notes: Vec<&ControlCard> = layout
            .cards
            .iter()
            .filter(|c| c.name == "note")
            .collect();
        assert_eq!(notes.len(), 2);
        for (card, rect) in notes.iter().zip(expected) {
            assert_eq!(card.rect, rect);
        }
        // Each card is a dismiss-by-index hit — the F9 center's row path.
        assert_eq!(
            layout.hit_at(100.0, 80.0).map(|i| i.target.clone()),
            Some(ControlTarget::Note { index: 0 })
        );
        assert_eq!(
            layout.hit_at(100.0, 146.0).map(|i| i.target.clone()),
            Some(ControlTarget::Note { index: 1 })
        );
        // The measured depth: header stack + both cards + the margin.
        assert_eq!(
            notes_panel_height(2, true),
            18.0 + 32.0 + 8.0 + 58.0 + 8.0 + 58.0 + 16.0
        );
        assert_eq!(panel_size(&model, Panel::Notifications), (372.0, 198.0));
    }

    #[test]
    fn the_center_header_carries_dnd_and_clear() {
        let config = config();
        let model = full_model();
        let (pixmap, layout) = paint_page(&model, &config, Panel::Notifications);
        // The DND switch sits in the header: a hit routes Dnd.
        let dnd = layout
            .items
            .iter()
            .find(|i| i.target == ControlTarget::Dnd)
            .expect("the DND switch is a hit");
        assert_eq!(dnd.rect.2, 44.0);
        assert_eq!(dnd.rect.3, 24.0);
        // Clear all sits at the header's right edge, reachable.
        let clear = layout
            .items
            .iter()
            .find(|i| i.target == ControlTarget::Clear)
            .expect("Clear all is a hit with rows present");
        assert!(clear.rect.0 > dnd.rect.0, "clear sits right of the switch");
        assert!(clear.rect.0 + clear.rect.2 <= 352.0, "inside the card column");
        // The title and the count draw: the title in ink, the count in
        // muted right after it.
        let ink = rgba(config.theme.fg);
        assert!(count_near((14.0, 18.0, 120.0, 32.0), &pixmap, ink, 60) > 30, "the title");
        let muted = rgba(config.theme.muted);
        assert!(count_near((60.0, 18.0, 160.0, 32.0), &pixmap, muted, 60) > 5, "the count");
        // The DND-off switch draws the PILL track + MUTED knob.
        let pill = token(&config, "pill");
        assert!(count_where(dnd.rect, &pixmap, |p| p == pill) > 100, "off track");
    }

    #[test]
    fn dnd_on_switches_the_track_to_accent() {
        let config = config();
        let mut model = full_model();
        model.notif_center.as_mut().expect("center").dnd = true;
        let (pixmap, layout) = paint_page(&model, &config, Panel::Notifications);
        let dnd = layout
            .items
            .iter()
            .find(|i| i.target == ControlTarget::Dnd)
            .expect("the switch");
        let accent = rgba(config.theme.accent);
        assert!(count_where(dnd.rect, &pixmap, |p| p == accent) > 100, "on track");
    }

    #[test]
    fn empty_state_shows_the_reference_card() {
        let config = config();
        let mut model = full_model();
        model.notif_center = Some(NotifCenterModel { dnd: false, rows: Vec::new() });
        let (pixmap, layout) = paint_page(&model, &config, Panel::Notifications);
        // No note hits; the 48px empty card draws under the header.
        assert!(!layout.items.iter().any(|i| matches!(i.target, ControlTarget::Note { .. })));
        let empty = layout
            .cards
            .iter()
            .find(|c| c.name == "empty")
            .expect("the empty card");
        assert_eq!(empty.rect, (14.0, 58.0, 338.0, 48.0));
        assert!(count_where(empty.rect, &pixmap, |p| p[3] > 0) > 500, "the empty card paints");
        assert!(count_near((40.0, 64.0, 220.0, 36.0), &pixmap, rgba(config.theme.muted), 60) > 10, "No notifications");
        assert_eq!(notes_panel_height(0, true), 18.0 + 32.0 + 8.0 + 48.0 + 16.0);

        // Center closed with nothing to show: no panel at all.
        assert_eq!(notes_panel_height(0, false), 0.0);
    }

    #[test]
    fn card_rows_follow_the_model_text() {
        let config = config();
        let mut model = full_model();
        let (pixmap, _) = paint_page(&model, &config, Panel::Notifications);
        let card0 = (14.0, 58.0, 338.0, 58.0);
        // The card's opaque background fills its whole box, so the honest
        // binding proof is a pixel DIFF against a repaint with swapped
        // text, not a visible-pixel total.
        let visible = count_where(card0, &pixmap, |p| p[3] > 0);
        assert!(visible > 200, "a note card paints, got {visible}");
        let ink = count_near((70.0, 70.0, 270.0, 18.0), &pixmap, rgba(config.theme.fg), 60);
        assert!(ink > 30, "the summary line draws, got {ink}");
        // Swap the first row's summary: the card's pixels follow it.
        model.notif_center.as_mut().expect("center").rows[0].summary = "Totally different".into();
        let (pixmap2, _) = paint_page(&model, &config, Panel::Notifications);
        let mut changed = 0usize;
        for y in 58..116u32 {
            for x in 14..352u32 {
                let a = pixmap.pixel(x, y).expect("in bounds").demultiply();
                let b = pixmap2.pixel(x, y).expect("in bounds").demultiply();
                if a != b {
                    changed += 1;
                }
            }
        }
        assert!(changed > 100, "the card binds the row, {changed} pixels moved");
    }

    #[test]
    fn the_list_caps_at_the_pinned_viewport() {
        let config = config();
        let mut model = full_model();
        model.notif_center.as_mut().expect("center").rows = (0..9)
            .map(|i| row(&format!("note {i}"), "app · body", "ahora"))
            .collect();
        let layout = layout_controls(&config, &model, Panel::Notifications);
        // Seven cards fit the pinned viewport; the rest wait for the
        // scroll wiring. The measured depth covers that stack (454px,
        // under the reference's 480 LIST_MAX) plus the header stack.
        let notes = layout.cards.iter().filter(|c| c.name == "note").count();
        assert_eq!(notes, MAX_ROWS);
        let stack = MAX_ROWS as f32 * NOTE_CARD_H + (MAX_ROWS - 1) as f32 * LIST_GAP;
        assert!(stack <= LIST_MAX, "MAX_ROWS respects the pinned viewport");
        assert_eq!(
            notes_panel_height(9, true),
            NOTES_TOP + HEADER_H + LIST_GAP + stack + NOTES_MARGIN
        );
    }

    // -----------------------------------------------------------------
    // Session menu: the pinned buttons and the seal
    // -----------------------------------------------------------------

    #[test]
    fn session_buttons_match_the_pinned_menu() {
        let config = config();
        let model = bare_model();
        let layout = layout_controls(&config, &model, Panel::Session);
        // Six 56px buttons around the seal, reference ACTIONS order:
        // three above, three below, 12px gaps, centered in the 82px
        // content width.
        let expected = [
            (13.0, 12.0, 56.0, 56.0),
            (13.0, 80.0, 56.0, 56.0),
            (13.0, 148.0, 56.0, 56.0),
            (13.0, 284.0, 56.0, 56.0),
            (13.0, 352.0, 56.0, 56.0),
            (13.0, 420.0, 56.0, 56.0),
        ];
        for (action, rect) in SESSION_ACTIONS.into_iter().zip(expected) {
            let hit = layout
                .items
                .iter()
                .find(|i| i.target == ControlTarget::Session(action))
                .unwrap_or_else(|| panic!("no {} button", action.name()));
            assert_eq!(hit.rect, rect, "{}", action.name());
        }
        // The seal card sits exactly in the middle band.
        let seal = layout
            .cards
            .iter()
            .find(|c| c.name == "seal")
            .expect("the seal");
        assert_eq!(seal.rect, (13.0, 216.0, 56.0, 56.0));
        // The pinned 88x488 box.
        assert_eq!(panel_size(&model, Panel::Session), SESSION_SIZE);
    }

    #[test]
    fn session_buttons_paint_cards_and_glyphs() {
        let config = config();
        let model = bare_model();
        let (pixmap, layout) = paint_page(&model, &config, Panel::Session);
        let card = token(&config, "card");
        let lock = layout
            .items
            .iter()
            .find(|i| i.target == ControlTarget::Session(SessionAction::Lock))
            .expect("lock button")
            .rect;
        assert!(count_where(lock, &pixmap, |p| p == card) > 1000, "the card background");
        let ink = rgba(config.theme.fg);
        assert!(count_where(lock, &pixmap, |p| p == ink) > 10, "the lock glyph");
        let seal = layout.cards.iter().find(|c| c.name == "seal").expect("seal").rect;
        assert!(count_where(seal, &pixmap, |p| p == rgba(config.theme.accent)) > 1000, "the seal");
    }

    // -----------------------------------------------------------------
    // The box: clipping and scale
    // -----------------------------------------------------------------

    #[test]
    fn paint_stays_inside_the_shown_box() {
        let config = config();
        let model = full_model();
        let mut pixmap = tiny_skia::Pixmap::new(340, 160).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_controls(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            Panel::Controls,
            PanelHole { from: 0.0, to: 200.0, depth: 80.0 },
            1.0,
        );
        // The painted layout is pixmap-local: nothing moves (from 0).
        let groove = slider(&layout, SliderKind::Volume).groove;
        assert_eq!(groove.1, 26.0);
        // Content paints inside the shown box…
        assert!(count_where((0.0, 0.0, 200.0, 80.0), &pixmap, |p| p[3] > 0) > 100);
        // …and nothing lands past the shown depth or the box's wall.
        assert_eq!(count_where((0.0, 81.0, 340.0, 79.0), &pixmap, |p| p[3] > 0), 0, "below the depth");
        assert_eq!(count_where((201.0, 0.0, 139.0, 160.0), &pixmap, |p| p[3] > 0), 0, "past the wall");
    }

    #[test]
    fn a_clamped_page_never_paints_past_the_box_edge() {
        let config = config();
        let model = bare_model();
        let mut pixmap = tiny_skia::Pixmap::new(88, 488).expect("session canvas");
        let mut engine = TextEngine::new();
        paint_controls(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            Panel::Session,
            PanelHole { from: 0.0, to: 60.0, depth: 488.0 },
            1.0,
        );
        // The 82px content clips at the shown wall; the border band stays
        // clear of page pixels.
        assert_eq!(count_where((61.0, 0.0, 27.0, 488.0), &pixmap, |p| p[3] > 0), 0);
        assert!(count_where((13.0, 12.0, 47.0, 56.0), &pixmap, |p| p[3] > 0) > 0, "the first button rides to the wall");
    }

    #[test]
    fn scale_two_paints_device_pixels() {
        let config = config();
        let model = full_model();
        let mut pixmap = tiny_skia::Pixmap::new(680, 320).expect("2x canvas");
        let mut engine = TextEngine::new();
        paint_controls(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            Panel::Controls,
            PanelHole::full(340.0, 160.0),
            2.0,
        );
        // The volume groove's PILL past the fill (logical 250, 28) sits
        // at device (500, 56).
        assert_eq!(px(&pixmap, 500, 56), token(&config, "pill"));
        // And the mute button's PILL away from its glyph and corner cut
        // (2 * (18, 30)).
        assert_eq!(px(&pixmap, 36, 60), token(&config, "pill"));
    }

    // -----------------------------------------------------------------
    // F16 S7: the OSD panel's page (reference modules/osd/Content.qml)
    // -----------------------------------------------------------------

    #[test]
    fn the_osd_page_measures_the_reference_tokens() {
        let model = full_model();
        assert_eq!(panel_size(&model, Panel::Osd), OSD_PAGE);
        assert_eq!(OSD_PAGE, (62.0, 344.0), "30 + 2·16 wide, 150·2 + 12 + 2·16 tall");
    }

    #[test]
    fn the_osd_page_plans_two_vertical_slider_columns() {
        let layout = layout_controls(&config(), &full_model(), Panel::Osd);
        let volume = slider(&layout, SliderKind::Volume);
        let bright = slider(&layout, SliderKind::Brightness);
        // Volume tops the page; brightness follows after the spacing gap.
        assert_eq!(volume.groove, (16.0, 16.0, 30.0, 150.0));
        assert_eq!(bright.groove, (16.0, 178.0, 30.0, 150.0));
        assert!(volume.vertical && bright.vertical, "the columns read down");
        // The press band is the whole slider box (the reference slider's
        // own input area).
        assert_eq!(volume.band, volume.groove);
        assert_eq!(bright.band, bright.groove);
        // Fractions read down the column: top full, bottom empty,
        // clamped past both ends.
        let mid_x = 16.0 + 15.0;
        assert_eq!(layout.slider_value_at(SliderKind::Volume, mid_x, 16.0), Some(1.0));
        assert_eq!(layout.slider_value_at(SliderKind::Volume, mid_x, 166.0), Some(0.0));
        assert!((layout.slider_value_at(SliderKind::Volume, mid_x, 91.0).unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(
            layout.slider_value_at(SliderKind::Volume, mid_x, 400.0),
            Some(0.0),
            "clamped below the column"
        );
    }

    #[test]
    fn the_osd_page_paints_filled_sliders_from_the_bottom() {
        let config = config();
        let mut model = full_model();
        model.audio.output = device(0.75, false); // 75% of the column
        model.brightness = 60.0; // (60-20)/80 = 0.5 of the column
        let (pixmap, _) = paint_page(&model, &config, Panel::Osd);
        let pill = token(&config, "pill");
        let umber = token(&config, "umber");
        let accent_deep = token(&config, "accent_deep");
        // Volume: bare track above the 75% line, fill below it.
        let above = (16.0, 16.0, 30.0, 150.0 * 0.25 - 14.0);
        assert!(count_where(above, &pixmap, |p| p == pill) > 100, "bare track above the fill");
        let accent = token(&config, "accent");
        let below = (16.0, 16.0 + 150.0 * 0.25 + 14.0, 30.0, 150.0 * 0.75 - 16.0);
        assert!(count_where(below, &pixmap, |p| p == accent) > 500, "fill up to the value");
        // The handle disc rides the fill's top (fill top at y = 53.5) in
        // full ink, reading against both the track and the fill.
        let ink = token(&config, "fg");
        let disc = (16.0 + 15.0 - 11.0, 53.5 - 11.0, 22.0, 22.0);
        assert!(count_where(disc, &pixmap, |p| p == ink) > 100, "the handle");
        // Brightness at 50%: fill top at y = 253.
        let disc = (16.0 + 15.0 - 11.0, 178.0 + 75.0 - 11.0, 22.0, 22.0);
        assert!(count_where(disc, &pixmap, |p| p == ink) > 100, "the brightness handle");
    }

    #[test]
    fn an_unavailable_sink_draws_the_osd_slider_dimmed() {
        let config = config();
        let mut model = full_model();
        model.audio.output = DeviceState {
            name: Some("gone".into()),
            volume: None,
            muted: false,
            available: false,
            reason: Some("sink died".into()),
        };
        let (pixmap, _) = paint_page(&model, &config, Panel::Osd);
        let umber = token(&config, "umber");
        let accent_deep = token(&config, "accent_deep");
        let accent = token(&config, "accent");
        let volume = (16.0, 16.0, 30.0, 150.0);
        // No invented fill, no handle: the honest bare track only.
        assert_eq!(count_where(volume, &pixmap, |p| p == umber), 0);
        assert_eq!(count_where(volume, &pixmap, |p| p == accent), 0);
        assert_eq!(count_where(volume, &pixmap, |p| p == token(&config, "fg")), 0);
        // The track still draws — dimmed, never blank.
        let dim_pill = count_where(volume, &pixmap, |p| p[3] > 0 && p[3] < 255);
        assert!(dim_pill > 500, "a dimmed track still draws, got {dim_pill}");
        // The brightness column stays live next to it (its cinnabar fill).
        let below = (16.0, 178.0 + 75.0 + 14.0, 30.0, 61.0);
        assert!(count_where(below, &pixmap, |p| p == accent) > 300, "brightness unaffected");
    }
}

