//! F15 T3: the vertical rail — the reference bar's configurable descendent.
//!
//! The Caelestia reference draws one slim bar down the left edge inside the
//! frame's paper (`bar.rs` @ 5bed682); this module re-states its geometry as
//! a function of `[desktop.rail]`: the configured groups stack top to
//! bottom and the free height splits evenly between them — the reference's
//! two equal `Spacer`s, generalized to N groups. Every measurement below is
//! the pinned upstream value (rail 60, pill 40, slots 28 at a 31 pitch,
//! clock icon 18 + 4 pad, mono-16 digit lines 19 with gap 2, 15/13 date
//! lines, 24px tray chips at an 8 gap, 12 between modules), and every pixel
//! comes from the shell's existing machinery: [`TextEngine`] for text,
//! `icons::resolve` and the horizontal bar's glyphs for icons, `[tokens]`
//! (via the document's eval context) for the palette.
//!
//! The module is deliberately surface-agnostic so T4 can wire it without
//! touching this code: [`layout_rail`] is pure geometry for hit testing,
//! [`paint_rail`] draws onto any pixmap at any scale and returns the same
//! layout. The natural T4 shape is the T2 left strip: its idle buffer is
//! `rail + screen_radius + 1` wide with its origin at the screen's top-left
//! corner, so rail-local coordinates are already surface-local — call
//! `paint_strip` for the paper, then [`paint_rail`] over it, and route
//! pointers through [`RailLayout::hit_at`].
//!
//! The rail's optional reference slots (T3 second slice) decorate the
//! configured groups: the logo tops the first rendered group and the
//! dashboard button, status pill and power button join the last one
//! (the reference's bottom cluster). They are `[desktop.rail]` knobs, not
//! module kinds — the module model stays untouched. The status pill is
//! the reference's statusIcons: one pill-colored surface carrying the
//! speaker and mic always, plus the battery (UPower's DisplayDevice)
//! and the power profile (power-profiles-daemon) while their state
//! exists — F18 T1; the power panel opens from either new slot.
//! Network and Bluetooth wait for T2/T3 the same way, and the layout
//! chip is a configured label until real keyboard-layout state lands.
//!
//! Overflows compact deterministically (the reference clamps its own
//! bar to 5..=10 workspaces): the active-window title shrinks toward a
//! 48px floor, then hides, then the media title and note go with it;
//! from there each pass drops one tray chip (one always stays) and
//! re-offers the optional slots in order layout, dashboard, status — the
//! logo yields only when nothing else is left, and the power button
//! anchors the bottom. Content and hits therefore stay inside a 720p
//! screen for every configured shape.
#![allow(dead_code)] // consumed by tests now and the T4 Wayland mapping next

use crate::audio::Device;
use crate::config::{ModuleKind, Value};
use crate::desktop::WORKSPACE_SLOTS_RANGE;
use crate::icons;
use crate::layout::Rect as LayoutRect;
use crate::media::PlaybackStatus;
use crate::theme::Rgba;

use super::{
    dimmed, draw_bell_icon, draw_icon, draw_mic_icon, draw_speaker_icon, fill_circle,
    fill_rounded, rgba, rect_contains, stroke_arc, stroke_polyline, BarConfig, BarModel, Rect,
    TextEngine, TextSpec, SPIKE_TEXT,
};
use tiny_skia::PremultipliedColorU8;

// --- reference measurements (pinned `bar.rs` @ 5bed682) -----------------

/// The bar column's `padding(14, 0)` — vertical, the rail's top/bottom pad.
const RAIL_PAD: f32 = 14.0;
/// `PILL_STYLE.width(40)` — the workspace pill and the clock digit box.
const PILL_W: f32 = 40.0;
/// `PILL_STYLE.radius(20)`.
const PILL_RADIUS: f32 = 20.0;
/// The workspaces pill's `padding(6, 6)`.
const PILL_PAD: f32 = 6.0;
/// `SLOT` — one workspace slot.
const SLOT: f32 = 28.0;
/// The workspace column's `gap(3)` (a 31px pitch).
const WS_GAP: f32 = 3.0;
/// Unfocused face dot: 6px (`dot(6.0)`); the focused face draws 8px.
const DOT: f32 = 3.0;
/// Rail icon glyph size (clock, bell, status, tray icons: 18px).
const ICON: f32 = 18.0;
/// A tray-style chip: icon 18 + `padding(3, 3)` on both sides.
const CHIP: f32 = 24.0;
const CHIP_PAD: f32 = 3.0;
/// The tray column's `gap(8)`.
const CHIP_GAP: f32 = 8.0;
/// The status pill's `gap(12)` — the gap between different modules.
const MODULE_GAP: f32 = 12.0;
/// The time icon (the reference's 18px symbolic clock face).
const CLOCK_ICON: f32 = 18.0;
/// The time icon's `padding_bottom(4)`.
const CLOCK_ICON_PB: f32 = 4.0;
/// `mono(16)` digits in a 40px-centered box.
const CLOCK_SIZE: f32 = 16.0;
/// The time column's `gap(2)`.
const CLOCK_GAP: f32 = 2.0;
/// The reference's `gap(6.0)` ahead of the date, folded into the clock
/// block (the config model has no separate date module).
const CLOCK_DATE_GAP: f32 = 6.0;
/// `%d` as `mono(15)`, `%b` as `sans(13)`, both muted.
const DATE_DAY: f32 = 15.0;
const DATE_MON: f32 = 13.0;
/// The now-playing note glyph (`folder-music` stands in as a drawn note).
const NOTE: f32 = 16.0;
/// The logo slot's 22px icon.
const LOGO: f32 = 22.0;
/// The reference's `gap(14)` between the logo and the workspaces pill.
const LOGO_GAP: f32 = 14.0;
/// The rotated title's box: `width(150).height(20)` pre-rotation, drawn
/// under the note with the column's `gap(8)`.
const TITLE_SIZE: f32 = 13.0;
const TITLE_W: f32 = 20.0;
const TITLE_MAX: f32 = 150.0;
const TITLE_MIN: f32 = 48.0;
const TITLE_GAP: f32 = 8.0;
/// The layout chip: `PILL_STYLE.height(30)` with `mono(13)` text.
const LAYOUT_H: f32 = 30.0;
/// The status pill's `padding(12, 0)`: one real icon tall (42px) —
/// speaker over mic with a 6px gap (66px).
const STATUS_PAD: f32 = 12.0;
/// The status pill's gap between its speaker and mic (the reference
/// iconColumn's collapsed-entry margin).
const STATUS_GAP: f32 = 6.0;
/// The active-window column's icon box (the rail's 18px icon slot).
const APP_ICON: f32 = 18.0;
/// The layout chip's `mono(13)` code.
const LAYOUT_TEXT: f32 = 13.0;

/// Upstream text metrics: the line box is `size * 1.2` rounded (`metrics()`
/// in crabshell-ui), at least a pixel.
fn line_height(size: f32) -> f32 {
    (size * 1.2).round().max(1.0)
}

/// The rail's palette slots: Ink tokens with theme fallbacks, so a config
/// without the extra tokens still paints legibly.
struct RailPalette {
    /// Token `pill` (reference PILL): pill and raised rail surfaces.
    pill: Rgba,
    /// Token `faint` (reference FAINT): empty-workspace dots.
    faint: Rgba,
    /// Token `accent_deep` (reference ACCENT_DEEP): the clock icon.
    accent_deep: Rgba,
}

impl RailPalette {
    fn of(config: &BarConfig) -> Self {
        let ctx = config.document.eval_context().ok();
        let token = |name: &str| {
            ctx.as_ref()
                .and_then(|ctx| ctx.token(name))
                .and_then(Value::as_color)
        };
        Self {
            pill: token("pill").unwrap_or(config.theme.card),
            faint: token("faint").unwrap_or(config.theme.muted),
            accent_deep: token("accent_deep").unwrap_or(config.theme.accent),
        }
    }
}

fn mono_spec(config: &BarConfig, size: f32) -> TextSpec<'_> {
    TextSpec {
        family: &config.document.desktop.fonts.mono,
        size,
        line_height: line_height(size),
    }
}

fn sans_spec(config: &BarConfig, size: f32) -> TextSpec<'_> {
    TextSpec {
        family: &config.document.desktop.fonts.sans,
        size,
        line_height: line_height(size),
    }
}

// --- hit-test model ------------------------------------------------------

/// What a click on a rail item means. T4 routes the actionable ones to
/// the horizontal bar's real actions: workspace focus (real workspaces
/// by stable id), SNI activate, mute toggles, and a PAUSE on the exact
/// player the drawn column rendered — resume belongs to T6's dashboard
/// media tab. The reserved targets stay no-ops until their desktop
/// panels land: `Dashboard`/`Clock` for T6, `Status`,
/// `Session` and `Notifications` (a desktop surface, not the bar's
/// center) for T7, `Layout` once compositor layout state exists. A
/// workspace index beyond the model's length (a padded placeholder slot
/// from `desktop.rail.min_workspaces`) means "focus that workspace
/// number" — via the serialized output pairing.
#[derive(Clone, Debug, PartialEq)]
pub enum RailTarget {
    /// Focus the workspace at this index of `BarModel::workspaces` (or,
    /// past its end, the padded placeholder slot's workspace number).
    Workspace { index: usize },
    /// The stacked clock block (reserved; T6 decides the desktop action).
    Clock,
    /// The now-playing note + rotated title. The payload is the exact
    /// playing player the drawn column rendered — a press commands THAT
    /// player, never a retargeted one (the audio panel's never-retarget
    /// rule; a dead player is rejected by the backend's owner check).
    /// PAUSE-ONLY: the press stops playback (CanPause); resume lands
    /// with T6's dashboard media tab.
    Media {
        identity: String,
        owner: String,
        status: PlaybackStatus,
        can_pause: bool,
    },
    /// Toggle the notification center (the horizontal bell's action).
    Notifications,
    /// Open the shared audio panel for this device.
    Audio { device: Device },
    /// Activate the SNI item with this key.
    Tray { key: String },
    /// The status pill's battery slot (F18 T1, S2): hover or press
    /// opens the power panel (percentage, state, profile rows).
    Battery,
    /// The status pill's Wi-Fi slot (F18 T2, S4): hover or press opens
    /// the Wi-Fi panel (radio switch, network rows, password entry).
    Wifi,
    /// The status pill's Bluetooth slot (F18 T3, S5): hover or press
    /// opens the Bluetooth panel (radio switch, device rows).
    Bluetooth,
    /// The status pill's power-profile slot (F18 T1, S3): hover or
    /// press opens the power panel; a profile row press switches.
    PowerProfile,
    /// The active-window column (T3 opens the reference's activewindow
    /// popout from it; one target for the whole column).
    ActiveWindow,
    /// The dashboard button (reserved; T6 opens the dashboard).
    Dashboard,
    /// The logo slot (F16 T3): toggles the bottom launcher drawer on
    /// click; hover opens nothing (the reference's taskbarLogo click).
    Launcher,
    /// The layout chip (reserved; switches the keyboard layout once the
    /// shell tracks real layout state).
    Layout,
    /// The status pill (reserved; T7's control center).
    Status,
    /// The power button (reserved; T7's session panel).
    Session,
    /// The settings gear (F17 T2): opens the settings panel surface so
    /// the shell style switches live in both directions. Click-only (no
    /// hover popout, no drawer).
    Settings,
}

/// One status-pill indicator slot, in drawn order (top to bottom).
/// Speaker and mic are the pill's original live indicators; battery
/// and power profile ride their own state and exist only while that
/// state exists (F18 T1). Wi-Fi and Bluetooth (T2/T3) will slot in
/// here the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusSlot {
    Speaker,
    Mic,
    /// F18 T2 (S4): the Wi-Fi indicator (only while NM + adapter exist).
    Wifi,
    /// F18 T3 (S5): the Bluetooth indicator (only while BlueZ + an
    /// adapter exist).
    Bluetooth,
    Battery,
    PowerProfile,
}

/// One hit-testable rail region, in rail-local logical pixels
/// (`(x, y, w, h)`; the rail surface's origin is the screen's top-left
/// corner, so these double as screen coordinates on the left edge).
#[derive(Clone, Debug, PartialEq)]
pub struct RailItem {
    pub rect: Rect,
    /// Index into `desktop.rail.groups`.
    pub group: usize,
    /// The configured module id this region belongs to.
    pub module: String,
    pub target: RailTarget,
}

/// The rail's layout for one frame: its configured width and every
/// item's region, top to bottom. Main keeps it like a [`super::BarLayout`]
/// and asks [`RailLayout::hit_at`] on pointer input.
#[derive(Clone, Debug, PartialEq)]
pub struct RailLayout {
    /// The configured rail width in logical px (`desktop.rail.width`).
    pub width: f32,
    /// The screen height the layout was computed for (logical px).
    pub height: f32,
    pub items: Vec<RailItem>,
}

impl RailLayout {
    /// The topmost item whose region contains the point, if any.
    pub fn hit_at(&self, x: f32, y: f32) -> Option<&RailItem> {
        self.items.iter().find(|item| rect_contains(item.rect, x, y))
    }
}

/// One drawable block: the paint-side counterpart of the layout items.
/// Blocks carry only rects and identity — state comes from the model at
/// paint time, so layout and draw can never disagree about what is live.
enum Block {
    Workspaces { pill: Rect, slots: Vec<Rect> },
    Clock {
        rect: Rect,
        hours: String,
        minutes: Option<String>,
        date: Option<(String, String)>,
    },
    /// The media column: the note on top and, while a title shows, the
    /// rotated title's box with the raw track title (paint elides it).
    Media {
        rect: Rect,
        title: Option<(Rect, String)>,
    },
    /// The active-window column (S3): the app icon on top and, while a
    /// title shows, the rotated title's box with its raw text (paint
    /// elides it). With no focused window the text is "Desktop".
    FocusedApp {
        rect: Rect,
        icon: Rect,
        title: Option<(Rect, String)>,
    },
    Bell(Rect),
    Speaker(Rect),
    Mic(Rect),
    Tray(Rect, String),
    /// The configured logo icon. The reference logo is not a button, so
    /// this block carries no hit item.
    Logo(Rect),
    /// The layout chip: the configured code on the reference's 40x30 pill.
    LayoutChip(Rect, String),
    /// The dashboard button's calendar glyph.
    Dashboard(Rect),
    /// The status pill (S4): one pill-colored surface carrying the
    /// indicator slots, each with its own hit target (F18 T1: the
    /// battery and power-profile slots join while their state exists).
    Status {
        rect: Rect,
        icons: Vec<(StatusSlot, Rect)>,
    },
    /// The bottom power button — the compact ladder never yields it.
    PowerButton(Rect),
    /// The settings gear (F17 T2): opens the settings panel from the
    /// desktop so the style switch works in both directions. A compact-
    /// ladder optional: it yields before the status pill.
    SettingsGear(Rect),
}

impl Block {
    fn rect(&self) -> Rect {
        match self {
            Block::Workspaces { pill, .. } => *pill,
            Block::Clock { rect, .. }
            | Block::Media { rect, .. }
            | Block::FocusedApp { rect, .. }
            | Block::Status { rect, .. }
            | Block::Logo(rect)
            | Block::LayoutChip(rect, _)
            | Block::Dashboard(rect)
            | Block::SettingsGear(rect)
            | Block::PowerButton(rect)
            | Block::Bell(rect)
            | Block::Speaker(rect)
            | Block::Mic(rect)
            | Block::Tray(rect, _) => *rect,
        }
    }

    /// Replaces the block's rects (a workspace's slots move with its pill).
    fn map_rects(self, map: impl Fn(Rect) -> Rect) -> Self {
        match self {
            Block::Workspaces { pill, slots } => Block::Workspaces {
                pill: map(pill),
                slots: slots.into_iter().map(map).collect(),
            },
            Block::Clock { rect, hours, minutes, date } => {
                Block::Clock { rect: map(rect), hours, minutes, date }
            }
            Block::Media { rect, title } => Block::Media {
                rect: map(rect),
                title: title.map(|(title_rect, text)| (map(title_rect), text)),
            },
            Block::FocusedApp { rect, icon, title } => Block::FocusedApp {
                rect: map(rect),
                icon: map(icon),
                title: title.map(|(title_rect, text)| (map(title_rect), text)),
            },
            Block::Logo(rect) => Block::Logo(map(rect)),
            Block::LayoutChip(rect, code) => Block::LayoutChip(map(rect), code),
            Block::Dashboard(rect) => Block::Dashboard(map(rect)),
            Block::SettingsGear(rect) => Block::SettingsGear(map(rect)),
            Block::Status { rect, icons } => Block::Status {
                rect: map(rect),
                icons: icons.into_iter().map(|(slot, icon)| (slot, map(icon))).collect(),
            },
            Block::PowerButton(rect) => Block::PowerButton(map(rect)),
            Block::Bell(rect) => Block::Bell(map(rect)),
            Block::Speaker(rect) => Block::Speaker(map(rect)),
            Block::Mic(rect) => Block::Mic(map(rect)),
            Block::Tray(rect, key) => Block::Tray(map(rect), key),
        }
    }

    fn offset_y(self, dy: f32) -> Self {
        self.map_rects(|rect| move_y(rect, dy))
    }

    /// Centers the block on the rail axis.
    fn centered(self, rail_w: f32) -> Self {
        let dx = cx_in(rail_w, self.rect().2);
        self.map_rects(|rect| move_x(rect, dx))
    }
}

fn move_y(rect: Rect, dy: f32) -> Rect {
    (rect.0, rect.1 + dy, rect.2, rect.3)
}

fn cx_in(rail_w: f32, w: f32) -> f32 {
    ((rail_w - w) / 2.0).max(0.0)
}

/// One configured group's content, laid out at its own y origin 0.
struct GroupPlan {
    blocks: Vec<Block>,
    items: Vec<RailItem>,
    height: f32,
}

impl GroupPlan {
    fn empty() -> Self {
        Self { blocks: Vec::new(), items: Vec::new(), height: 0.0 }
    }

    /// Appends one module's blocks after a `MODULE_GAP`, translating their
    /// rects down to the group's running height and centering each block
    /// on the rail axis. Items already carry their final x (the builders
    /// center them with the same `cx_in` the blocks get), only their y
    /// translates here.
    fn push_module(
        &mut self,
        rail_w: f32,
        group: usize,
        module: &str,
        next: Vec<Block>,
        items: Vec<RailItem>,
    ) {
        let dy = if self.height > 0.0 { self.height + MODULE_GAP } else { 0.0 };
        let mut module_h = 0.0_f32;
        for block in next {
            let (bx, by, _, bh) = block.rect();
            module_h = module_h.max(by + bh);
            debug_assert_eq!(bx, 0.0, "blocks are built at x 0 and centered here");
            self.blocks.push(block.offset_y(dy).centered(rail_w));
        }
        self.height = dy + module_h;
        for mut item in items {
            item.rect = move_y(item.rect, dy);
            item.group = group;
            item.module = module.to_string();
            self.items.push(item);
        }
    }

    /// Tops the group with the configured logo: a 22px icon block plus the
    /// reference's 14px gap ahead of whatever rendered first. The logo is
    /// a button (the reference taskbarLogo toggles the launcher), so its
    /// hit moves with the block.
    fn prepend_logo(&mut self, rail_w: f32, group: usize) {
        let dy = LOGO + LOGO_GAP;
        let mut blocks = Vec::with_capacity(self.blocks.len() + 1);
        blocks.push(Block::Logo((0.0, 0.0, LOGO, LOGO)).centered(rail_w));
        blocks.extend(self.blocks.drain(..).map(|block| block.offset_y(dy)));
        self.blocks = blocks;
        for item in &mut self.items {
            item.rect = move_y(item.rect, dy);
        }
        self.items.push(RailItem {
            rect: (cx_in(rail_w, LOGO), 0.0, LOGO, LOGO),
            group,
            module: "logo".to_string(),
            target: RailTarget::Launcher,
        });
        self.height += dy;
    }
}

fn move_x(rect: Rect, dx: f32) -> Rect {
    (rect.0 + dx, rect.1, rect.2, rect.3)
}

/// What the compact ladder may still yield. Everything starts at the
/// configured shape and switches off one piece at a time, rebuilding and
/// re-measuring after each yield.
struct RailState {
    /// The active-window column's rotated title box height while it
    /// shows (between `TITLE_MIN` and `TITLE_MAX`).
    app_title_h: f32,
    app_title_shown: bool,
    /// The media column's rotated title box height while it shows
    /// (between `TITLE_MIN` and `TITLE_MAX`).
    title_h: f32,
    title_shown: bool,
    media_shown: bool,
    /// Tray chips still rendered (`usize::MAX` = all of them).
    tray_keep: usize,
    layout_on: bool,
    dashboard_on: bool,
    status_on: bool,
    settings_on: bool,
    logo_on: bool,
}

impl RailState {
    fn of(config: &BarConfig) -> Self {
        let rail = &config.document.desktop.rail;
        Self {
            app_title_h: TITLE_MAX,
            app_title_shown: true,
            title_h: TITLE_MAX,
            title_shown: true,
            media_shown: true,
            tray_keep: usize::MAX,
            layout_on: !rail.layout_code.is_empty(),
            dashboard_on: rail.dashboard,
            status_on: rail.status,
            settings_on: rail.settings,
            logo_on: !rail.logo.is_empty(),
        }
    }
}

/// The first PLAYING player with a title — the media module's real data
/// and the identity a media press must command (the drawn pixels' owner).
fn playing_player(model: &BarModel) -> Option<&crate::media::PlayerState> {
    model
        .media
        .iter()
        .find(|player| {
            player.status == PlaybackStatus::Playing && !player.track.title.is_empty()
        })
}

/// The first playing track's title — the media module's real data.
fn playing_title(model: &BarModel) -> Option<&str> {
    playing_player(model).map(|player| player.track.title.as_str())
}

/// One configuration of the rail: every group's content at its own y
/// origin 0, plus the total stacked height. The reference's fixed slots
/// decorate the rendered groups — the logo tops the first one, the
/// bottom cluster (layout, dashboard, status, power) joins the last one.
fn build(
    config: &BarConfig,
    model: &BarModel,
    rail_w: f32,
    state: &RailState,
) -> (Vec<GroupPlan>, f32) {
    let mut groups: Vec<GroupPlan> = Vec::new();
    for (group_index, group) in config.document.desktop.rail.groups.iter().enumerate() {
        let mut plan = GroupPlan::empty();
        for module_id in &group.modules {
            let Some(decl) = config.document.modules.get(module_id) else {
                continue; // defensive: the parser rejects these for real
            };
            match decl.kind {
                ModuleKind::Workspaces => {
                    workspaces(&mut plan, rail_w, group_index, module_id, model, config);
                }
                ModuleKind::Clock => {
                    clock(&mut plan, rail_w, group_index, module_id, model, config);
                }
                ModuleKind::Media => {
                    media(&mut plan, rail_w, group_index, module_id, model, state);
                }
                ModuleKind::FocusedApp => {
                    focused_app(&mut plan, rail_w, group_index, module_id, model, state);
                }
                ModuleKind::Notifications => {
                    chip(&mut plan, rail_w, group_index, module_id, RailTarget::Notifications, Block::Bell);
                }
                ModuleKind::Audio => audio(&mut plan, rail_w, group_index, module_id),
                ModuleKind::Tray => {
                    tray(&mut plan, rail_w, group_index, module_id, model, state.tray_keep);
                }
            }
        }
        groups.push(plan);
    }

    if state.logo_on {
        if let Some((index, first)) = groups
            .iter_mut()
            .enumerate()
            .find(|(_, group)| group.height > 0.0)
        {
            first.prepend_logo(rail_w, index);
        }
    }
    // The bottom cluster joins the last RENDERED group; with no group at
    // all — a bare `[desktop] enabled = true`, or defaults with an empty
    // groups list — it still renders on its own (L8 S3 #5): the settings
    // gear is the only way back to the panel and must exist in EVERY
    // desktop layout.
    let cluster_group = match groups.iter().rposition(|group| group.height > 0.0) {
        Some(last) => last,
        None => {
            groups.push(GroupPlan::empty());
            groups.len() - 1
        }
    };
    {
        let cluster = &mut groups[cluster_group];
        if state.layout_on {
            layout_chip(cluster, rail_w, cluster_group, "layout", &config.document.desktop.rail.layout_code);
        }
        if state.dashboard_on {
            chip(cluster, rail_w, cluster_group, "dashboard", RailTarget::Dashboard, Block::Dashboard);
        }
        if state.status_on {
            status(cluster, rail_w, cluster_group, "status", model);
        }
        if state.settings_on {
            settings_gear(cluster, rail_w, cluster_group);
        }
        if config.document.desktop.rail.power {
            power(cluster, rail_w, cluster_group, "power");
        }
    }

    let content: f32 = groups.iter().map(|group| group.height).sum();
    (groups, content)
}

/// Rebuilds `groups`/`content` for a mutated ladder state.
fn rebuild(
    config: &BarConfig,
    model: &BarModel,
    rail_w: f32,
    state: &RailState,
    groups: &mut Vec<GroupPlan>,
    content: &mut f32,
) {
    let (next, next_content) = build(config, model, rail_w, state);
    *groups = next;
    *content = next_content;
}

/// The deterministic overflow ladder. The media column gives up its
/// rotated title gracefully (shrink toward the 48px floor, hide the
/// title, hide the note); after that each pass drops one tray chip —
/// one always stays — and re-offers the optional slots in order
/// layout, dashboard, status; the logo yields only when nothing else is
/// left, and the power button and the settings gear never do (the gear
/// is the only way back to the panel — losing it would one-way the
/// style switch, L8 S3 #5). Every yield stops as soon as the content
/// fits the screen's pads again with a module gap to spare between the
/// rendered groups.
fn compact(
    config: &BarConfig,
    model: &BarModel,
    rail_w: f32,
    state: &mut RailState,
    groups: &mut Vec<GroupPlan>,
    content: &mut f32,
    budget: f32,
) {
    // The ladder's target keeps one module gap of separation between the
    // rendered groups, so a compacted rail never fuses its sections.
    let fits = |groups: &[GroupPlan], content: f32| {
        let placed = groups.iter().filter(|group| group.height > 0.0).count();
        let reserve = if placed > 1 { (placed - 1) as f32 * MODULE_GAP } else { 0.0 };
        content <= budget - reserve
    };

    // Phase A: titles first — the active window's (S3 keeps the column
    // standing; only its rotated title yields), then the media column's.
    if state.app_title_shown {
        let shed = *content - budget;
        state.app_title_h = (TITLE_MAX - shed).max(TITLE_MIN);
        rebuild(config, model, rail_w, state, groups, content);
        if fits(groups, *content) {
            return;
        }
        state.app_title_shown = false;
        rebuild(config, model, rail_w, state, groups, content);
        if fits(groups, *content) {
            return;
        }
    }

    // Phase A: the media column, gently.
    if state.media_shown && playing_title(model).is_some() {
        if state.title_shown {
            let shed = *content - budget;
            state.title_h = (TITLE_MAX - shed).max(TITLE_MIN);
            rebuild(config, model, rail_w, state, groups, content);
            if fits(groups, *content) {
                return;
            }
            state.title_shown = false;
            rebuild(config, model, rail_w, state, groups, content);
        }
        if fits(groups, *content) {
            return;
        }
        state.media_shown = false;
        rebuild(config, model, rail_w, state, groups, content);
        if fits(groups, *content) {
            return;
        }
    }

    // Phase B: one chip and one slot per pass.
    loop {
        let mut yielded = false;
        let rendered = model.tray.len().min(state.tray_keep);
        if rendered > 1 {
            state.tray_keep = rendered - 1;
            rebuild(config, model, rail_w, state, groups, content);
            yielded = true;
            if fits(groups, *content) {
                return;
            }
        }
        if state.layout_on {
            state.layout_on = false;
            rebuild(config, model, rail_w, state, groups, content);
            yielded = true;
            if fits(groups, *content) {
                return;
            }
        }
        if state.dashboard_on {
            state.dashboard_on = false;
            rebuild(config, model, rail_w, state, groups, content);
            yielded = true;
            if fits(groups, *content) {
                return;
            }
        }
        if state.status_on {
            state.status_on = false;
            rebuild(config, model, rail_w, state, groups, content);
            yielded = true;
            if fits(groups, *content) {
                return;
            }
        }
        if !yielded {
            break;
        }
    }

    // Phase C: the logo is the last optional piece; the power button
    // anchors the bottom and never yields.
    if state.logo_on {
        state.logo_on = false;
        rebuild(config, model, rail_w, state, groups, content);
    }
}

/// Lays the configured rail groups out for one screen height: groups stack
/// top to bottom from the pad and the free height splits evenly between
/// them (the reference's two equal Spacers, generalized to N groups).
fn plan(config: &BarConfig, model: &BarModel, height: f32) -> (RailLayout, Vec<Block>) {
    let rail_w = config.document.desktop.rail.width as f32;
    let budget = height - 2.0 * RAIL_PAD;
    let mut state = RailState::of(config);
    let (mut groups, mut content) = build(config, model, rail_w, &state);
    if content > budget {
        compact(config, model, rail_w, &mut state, &mut groups, &mut content, budget);
    }

    // Invisible (empty) groups never consume a spacer slot: the gaps go
    // between the groups that actually rendered something.
    let placed = groups.iter().filter(|group| group.height > 0.0).count();
    let gap = if placed > 1 {
        ((budget - content) / (placed - 1) as f32).max(0.0)
    } else {
        0.0
    };
    let mut items = Vec::new();
    let mut blocks = Vec::new();
    let mut y = RAIL_PAD;
    for group in groups {
        for block in group.blocks {
            blocks.push(block.offset_y(y));
        }
        items.extend(group.items.iter().cloned().map(|mut item| {
            item.rect = move_y(item.rect, y);
            item
        }));
        if group.height > 0.0 {
            y += group.height + gap;
        }
    }
    let layout = RailLayout { width: rail_w, height, items };
    (layout, blocks)
}

fn workspaces(
    plan: &mut GroupPlan,
    rail_w: f32,
    group: usize,
    module: &str,
    model: &BarModel,
    config: &BarConfig,
) {
    let count = model.workspaces.len();
    if count == 0 {
        return;
    }
    // The reference clamps its own bar to 5..=10 workspaces: model state
    // renders first, then faint placeholder dots pad to the configured
    // minimum, never past the 10-slot clamp.
    let visible = count
        .max(config.document.desktop.rail.min_workspaces as usize)
        .min(WORKSPACE_SLOTS_RANGE.1 as usize);
    let pill_h = 2.0 * PILL_PAD + visible as f32 * SLOT + (visible - 1) as f32 * WS_GAP;
    let pill = (0.0, 0.0, PILL_W, pill_h);
    let slot_x = cx_in(rail_w, PILL_W) + PILL_PAD;
    let mut slots = Vec::with_capacity(visible);
    let mut items = Vec::with_capacity(visible);
    for index in 0..visible {
        let y = PILL_PAD + index as f32 * (SLOT + WS_GAP);
        let rect = (slot_x, y, SLOT, SLOT);
        slots.push((PILL_PAD, y, SLOT, SLOT));
        items.push(RailItem {
            rect,
            group,
            module: module.to_string(),
            // Padded placeholder slots hit as "focus that workspace
            // number" — compositors create it on demand; T4 decides.
            target: RailTarget::Workspace { index },
        });
    }
    plan.push_module(rail_w, group, module, vec![Block::Workspaces { pill, slots }], items);
}

fn clock(
    plan: &mut GroupPlan,
    rail_w: f32,
    group: usize,
    module: &str,
    model: &BarModel,
    config: &BarConfig,
) {
    // "HH:mm" stacks hour over minute (the reference strftime split); a
    // string without ':' draws on one line instead of mangling.
    let (hours, minutes) = match model.time_text.split_once(':') {
        Some((h, m)) => (h.to_string(), Some(m.to_string())),
        None => (model.time_text.clone(), None),
    };
    // "lun 25 dic" -> day "25" over month "dic" — only with the rail's
    // show_date knob on (the reference clock's showDate, default off).
    let words: Vec<&str> = model.date_text.split_whitespace().collect();
    let date = if config.document.desktop.rail.show_date {
        (words.len() >= 2).then(|| {
            (words[words.len() - 2].to_string(), words[words.len() - 1].to_string())
        })
    } else {
        None
    };
    let mut block_h = CLOCK_ICON + CLOCK_ICON_PB + line_height(CLOCK_SIZE);
    if minutes.is_some() {
        block_h += CLOCK_GAP + line_height(CLOCK_SIZE);
    }
    if date.is_some() {
        block_h += CLOCK_DATE_GAP + line_height(DATE_DAY) + line_height(DATE_MON);
    }
    let rect = (cx_in(rail_w, PILL_W), 0.0, PILL_W, block_h);
    let item = RailItem { rect, group, module: module.to_string(), target: RailTarget::Clock };
    plan.push_module(
        rail_w,
        group,
        module,
        vec![Block::Clock { rect: (0.0, 0.0, PILL_W, block_h), hours, minutes, date }],
        vec![item],
    );
}

fn media(
    plan: &mut GroupPlan,
    rail_w: f32,
    group: usize,
    module: &str,
    model: &BarModel,
    state: &RailState,
) {
    // The reference's visible gate: only while a track actually plays.
    let Some(raw) = playing_title(model) else {
        return;
    };
    if !state.media_shown {
        return;
    }
    // The note on top and, while the title shows, the rotated title's
    // box under it (the whole column is the Media hit). The raw title
    // rides in the block; paint elides it to the box.
    let (column_h, title) = if state.title_shown {
        (
            NOTE + TITLE_GAP + state.title_h,
            Some(((0.0, NOTE + TITLE_GAP, TITLE_W, state.title_h), raw.to_string())),
        )
    } else {
        (NOTE, None)
    };
    let rect = (cx_in(rail_w, TITLE_W), 0.0, TITLE_W, column_h);
    // The hit captures the drawn player: a press commands THAT player,
    // never whatever happens to play when the click lands.
    let player = playing_player(model);
    let item = RailItem {
        rect,
        group,
        module: module.to_string(),
        target: RailTarget::Media {
            identity: player.map_or(String::new(), |p| p.identity.clone()),
            owner: player.map_or(String::new(), |p| p.owner.clone()),
            status: player.map_or(PlaybackStatus::default(), |p| p.status),
            can_pause: player.is_some_and(|p| p.can_pause),
        },
    };
    plan.push_module(
        rail_w,
        group,
        module,
        vec![Block::Media { rect: (0.0, 0.0, TITLE_W, column_h), title }],
        vec![item],
    );
}

fn chip(
    plan: &mut GroupPlan,
    rail_w: f32,
    group: usize,
    module: &str,
    target: RailTarget,
    wrap: impl Fn(Rect) -> Block,
) {
    let rect = (cx_in(rail_w, CHIP), 0.0, CHIP, CHIP);
    let item = RailItem { rect, group, module: module.to_string(), target };
    plan.push_module(rail_w, group, module, vec![wrap((0.0, 0.0, CHIP, CHIP))], vec![item]);
}

/// The active-window column (S3): the app icon on top, the rotated
/// window title under it — both in accent ink, one hit for the whole
/// column. With no focused window it shows exactly "Desktop" over the
/// desktop glyph. The rail never hides the column (`hide_empty` is the
/// horizontal bar's knob; the reference bar always keeps its
/// activeWindow entry) — only the compact ladder may yield the title.
fn focused_app(
    plan: &mut GroupPlan,
    rail_w: f32,
    group: usize,
    module: &str,
    model: &BarModel,
    state: &RailState,
) {
    // S10: the label is the app's human name (the model resolves the
    // desktop entry's Name= and falls back to the app id; main.rs's
    // human_app_name), never the window title — the title shows only
    // in the hover popout. "Desktop" stands when nothing is focused.
    let title_text = if model.focused_app.is_empty() {
        "Desktop".to_string()
    } else {
        model.focused_app.clone()
    };
    let title = state
        .app_title_shown
        .then(|| ((0.0, APP_ICON + TITLE_GAP, TITLE_W, state.app_title_h), title_text));
    let column_h = match &title {
        Some((rect, _)) => rect.1 + rect.3,
        None => APP_ICON,
    };
    let rect = (cx_in(rail_w, TITLE_W), 0.0, TITLE_W, column_h);
    let item = RailItem {
        rect,
        group,
        module: module.to_string(),
        target: RailTarget::ActiveWindow,
    };
    plan.push_module(
        rail_w,
        group,
        module,
        vec![Block::FocusedApp {
            rect: (0.0, 0.0, TITLE_W, column_h),
            icon: ((TITLE_W - APP_ICON) / 2.0, 0.0, APP_ICON, APP_ICON),
            title,
        }],
        vec![item],
    );
}

fn audio(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str) {
    let x = cx_in(rail_w, CHIP);
    let speaker = (x, 0.0, CHIP, CHIP);
    let mic = (x, CHIP + CHIP_GAP, CHIP, CHIP);
    let items = vec![
        RailItem {
            rect: speaker,
            group,
            module: module.to_string(),
            target: RailTarget::Audio { device: Device::Output },
        },
        RailItem {
            rect: mic,
            group,
            module: module.to_string(),
            target: RailTarget::Audio { device: Device::Mic },
        },
    ];
    plan.push_module(
        rail_w,
        group,
        module,
        vec![
            Block::Speaker((0.0, 0.0, CHIP, CHIP)),
            Block::Mic((0.0, CHIP + CHIP_GAP, CHIP, CHIP)),
        ],
        items,
    );
}

fn tray(
    plan: &mut GroupPlan,
    rail_w: f32,
    group: usize,
    module: &str,
    model: &BarModel,
    keep: usize,
) {
    let x = cx_in(rail_w, CHIP);
    let mut blocks = Vec::new();
    let mut items = Vec::new();
    for chip_model in model.tray.iter().take(keep) {
        let index = items.len() as f32;
        let rect = (x, index * (CHIP + CHIP_GAP), CHIP, CHIP);
        blocks.push(Block::Tray((0.0, index * (CHIP + CHIP_GAP), CHIP, CHIP), chip_model.key.clone()));
        items.push(RailItem {
            rect,
            group,
            module: module.to_string(),
            target: RailTarget::Tray { key: chip_model.key.clone() },
        });
    }
    if !blocks.is_empty() {
        plan.push_module(rail_w, group, module, blocks, items);
    }
}

/// The keyboard-layout chip: the reference's `PILL_STYLE.height(30)` pill
/// carrying the configured code (the shell tracks no layout state yet).
fn layout_chip(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str, code: &str) {
    let rect = (cx_in(rail_w, PILL_W), 0.0, PILL_W, LAYOUT_H);
    let item = RailItem { rect, group, module: module.to_string(), target: RailTarget::Layout };
    plan.push_module(
        rail_w,
        group,
        module,
        vec![Block::LayoutChip((0.0, 0.0, PILL_W, LAYOUT_H), code.to_string())],
        vec![item],
    );
}

/// The status pill (S4): the reference's rounded surface carrying the
/// indicators backed by real shell state. Speaker and mic always render
/// (their unavailability draws dimmed, the audio rule); the battery and
/// power-profile slots join the stack only while their own state exists
/// (F18 T1, the S2/S3 gates), so a desktop machine keeps the exact
/// two-icon pill. One hit per icon, tiling the pill, so the popout and
/// press routing can open the power panel from either new slot. The
/// order — speaker, mic, battery, power profile — is where T2/T3's
/// Wi-Fi and Bluetooth icons slot in.
fn status(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str, model: &BarModel) {
    let mut slots = vec![(StatusSlot::Speaker, RailTarget::Audio { device: Device::Output })];
    slots.push((StatusSlot::Mic, RailTarget::Audio { device: Device::Mic }));
    if model.wifi.is_some() {
        slots.push((StatusSlot::Wifi, RailTarget::Wifi));
    }
    if model.bluetooth.is_some() {
        slots.push((StatusSlot::Bluetooth, RailTarget::Bluetooth));
    }
    if model.battery.is_some() {
        slots.push((StatusSlot::Battery, RailTarget::Battery));
    }
    if model.power_profiles.is_some() {
        slots.push((StatusSlot::PowerProfile, RailTarget::PowerProfile));
    }
    let count = slots.len() as f32;
    let height = 2.0 * STATUS_PAD + count * ICON + (count - 1.0) * STATUS_GAP;
    let pitch = ICON + STATUS_GAP;
    let x = cx_in(rail_w, PILL_W);
    let icon_x = (PILL_W - ICON) / 2.0;
    // One hit per icon, tiling the pill: each tile spans from the pill
    // edge (or the midpoint between neighbouring icon centers) to the
    // next midpoint. For the two-icon pill this reproduces the pinned
    // 33/33 split exactly.
    let boundary = |j: usize| -> f32 {
        match j {
            0 => 0.0,
            j if j as f32 == count => height,
            _ => STATUS_PAD - STATUS_GAP / 2.0 + j as f32 * pitch,
        }
    };
    let items = slots
        .iter()
        .enumerate()
        .map(|(index, (_, target))| RailItem {
            rect: (x, boundary(index), PILL_W, boundary(index + 1) - boundary(index)),
            group,
            module: module.to_string(),
            target: target.clone(),
        })
        .collect::<Vec<_>>();
    let icons = slots
        .iter()
        .enumerate()
        .map(|(index, (slot, _))| {
            (
                *slot,
                (icon_x, STATUS_PAD + index as f32 * (ICON + STATUS_GAP), ICON, ICON),
            )
        })
        .collect::<Vec<_>>();
    plan.push_module(
        rail_w,
        group,
        module,
        vec![Block::Status {
            rect: (0.0, 0.0, PILL_W, height),
            icons,
        }],
        items,
    );
}

/// The bottom power button: a 40x40 pill like the reference's session
/// button. The compact ladder never yields it.
fn power(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str) {
    let rect = (cx_in(rail_w, PILL_W), 0.0, PILL_W, PILL_W);
    let item = RailItem { rect, group, module: module.to_string(), target: RailTarget::Session };
    plan.push_module(
        rail_w,
        group,
        module,
        vec![Block::PowerButton((0.0, 0.0, PILL_W, PILL_W))],
        vec![item],
    );
}

/// The settings gear (F17 T2): the same 40x40 pill as the power button,
/// right above it. One hit opens the settings panel from the desktop —
/// the discoverable entry that keeps the style switch two-way. Like the
/// power button it anchors the bottom: the compact ladder never yields
/// it (L8 S3 #5).
fn settings_gear(plan: &mut GroupPlan, rail_w: f32, group: usize) {
    let rect = (cx_in(rail_w, PILL_W), 0.0, PILL_W, PILL_W);
    let item = RailItem { rect, group, module: "settings".to_string(), target: RailTarget::Settings };
    plan.push_module(
        rail_w,
        group,
        "settings",
        vec![Block::SettingsGear((0.0, 0.0, PILL_W, PILL_W))],
        vec![item],
    );
}

// --- public API ----------------------------------------------------------

/// The rail's layout for one frame: pure geometry, no painting. T4 hit
/// tests pointers against this; draw [`Block`] state via [`paint_rail`].
pub fn layout_rail(config: &BarConfig, model: &BarModel, height: f32) -> RailLayout {
    plan(config, model, height).0
}

/// Paints the rail's content into `pixmap` at `scale` (logical px × scale,
/// the same convention as `draw_bar`) and returns the hit-test layout.
///
/// The pixmap carries no paper: the rail draws over whatever the T2 left
/// strip already painted (`paint_strip`), mirroring the reference — the
/// bar "is drawn inside the frame's paper, so it has no background of its
/// own". The natural buffer is the strip's: `(rail + screen_radius + 1) ×
/// screen_height` at scale, origin at the screen's top-left corner, so
/// rail-local coordinates are surface-local.
pub fn paint_rail(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    config: &BarConfig,
    scale: f32,
) -> RailLayout {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let height = pixmap.height() as f32 / scale;
    let (layout, blocks) = plan(config, model, height);
    let palette = RailPalette::of(config);
    for block in &blocks {
        draw_block(pixmap, engine, model, config, &palette, scale, block);
    }
    layout
}

fn draw_block(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    config: &BarConfig,
    palette: &RailPalette,
    s: f32,
    block: &Block,
) {
    let theme = &config.theme;
    match block {
        Block::Workspaces { pill, slots } => {
            let (x, y, w, h) = *pill;
            fill_rounded(pixmap, x * s, y * s, w * s, h * s, PILL_RADIUS * s, rgba(palette.pill));
            for (index, slot) in slots.iter().enumerate() {
                let cx = (slot.0 + SLOT / 2.0) * s;
                let cy = (slot.1 + SLOT / 2.0) * s;
                let Some(chip_model) = model.workspaces.get(index) else {
                    // A padded placeholder slot: the faint token's dot.
                    fill_circle(pixmap, cx, cy, DOT * s, rgba(palette.faint));
                    continue;
                };
                if chip_model.focused {
                    // The reference's cinnabar disc with a light face dot.
                    fill_circle(pixmap, cx, cy, SLOT / 2.0 * s, rgba(theme.accent));
                    fill_circle(pixmap, cx, cy, (DOT + 1.0) * s, rgba(theme.on_accent));
                } else {
                    let color = if chip_model.urgent { theme.urgent } else { theme.muted };
                    fill_circle(pixmap, cx, cy, DOT * s, rgba(color));
                }
            }
        }
        Block::Clock { rect, hours, minutes, date } => {
            let (x, y, w, _) = *rect;
            // The calendar glyph (the reference clock's calendar_month):
            // the hand-drawn calendar in deep accent.
            let ink = rgba(palette.accent_deep);
            let cx = (x + w / 2.0) * s;
            let cy = (y + (ICON + 1.0) / 2.0) * s;
            draw_calendar_glyph(pixmap, cx, cy, s, ink);
            // Hour over minute, mono digits centered in the 40px box.
            let mono = mono_spec(config, CLOCK_SIZE);
            let mut ty = y + ICON + CLOCK_ICON_PB;
            draw_centered(pixmap, engine, hours, x, ty, w, &mono, s, rgba(theme.fg));
            if let Some(minutes) = minutes {
                ty += line_height(CLOCK_SIZE) + CLOCK_GAP;
                draw_centered(pixmap, engine, minutes, x, ty, w, &mono, s, rgba(theme.muted));
            }
            if let Some((day, month)) = date {
                ty += line_height(CLOCK_SIZE) + CLOCK_DATE_GAP;
                draw_centered(
                    pixmap,
                    engine,
                    day,
                    x,
                    ty,
                    w,
                    &mono_spec(config, DATE_DAY),
                    s,
                    rgba(theme.muted),
                );
                draw_centered(
                    pixmap,
                    engine,
                    month,
                    x,
                    ty + line_height(DATE_DAY),
                    w,
                    &sans_spec(config, DATE_MON),
                    s,
                    rgba(theme.muted),
                );
            }
        }
        Block::Media { rect, title } => {
            // An eighth note in the column's top box: head, stem, flag —
            // accent ink (the reference's folder-music stand-in).
            let color = rgba(theme.accent);
            let cx = (rect.0 + rect.2 / 2.0) * s;
            let cy = (rect.1 + NOTE / 2.0) * s;
            fill_circle(pixmap, cx - 2.2 * s, cy + 4.2 * s, 2.8 * s, color);
            stroke_polyline(
                pixmap,
                &[(cx + 0.4 * s, cy + 3.8 * s), (cx + 0.4 * s, cy - 5.5 * s)],
                1.6 * s,
                color,
            );
            stroke_polyline(
                pixmap,
                &[(cx + 0.4 * s, cy - 5.5 * s), (cx + 5.2 * s, cy - 3.4 * s)],
                1.6 * s,
                color,
            );
            if let Some((title_rect, raw)) = title {
                draw_rotated_title(pixmap, engine, config, s, *title_rect, raw, rgba(theme.muted));
            }
        }
        Block::FocusedApp { icon, title, .. } => {
            // The resolved app icon when the model has one, otherwise the
            // desktop glyph; the reference colours the whole entry with
            // palette.primary — the shell's accent.
            let color = rgba(theme.accent);
            match &model.focused_app_icon {
                Some(app_icon) => {
                    draw_icon(pixmap, app_icon, LayoutRect::new(icon.0, icon.1, icon.2, icon.3), s);
                }
                None => {
                    let (cx, cy) = chip_center(*icon, s);
                    draw_desktop_glyph(pixmap, cx, cy, s, color);
                }
            }
            if let Some((title_rect, raw)) = title {
                draw_rotated_title(pixmap, engine, config, s, *title_rect, raw, color);
            }
        }
        Block::Bell(rect) => {
            let (x, y, w, h) = *rect;
            let cx = (x + w / 2.0) * s;
            let cy = (y + h / 2.0) * s;
            draw_bell_icon(pixmap, cx, cy, s, rgba(theme.fg));
            // The horizontal bar's unseen badge: an urgent disc with the
            // count, capped at "9+".
            if model.notif_unseen > 0 {
                let count = if model.notif_unseen > 9 {
                    "9+".to_string()
                } else {
                    model.notif_unseen.to_string()
                };
                let br = 7.0 * s;
                let bcx = (x + w) * s - 2.0 * s;
                let bcy = y * s + 2.0 * s;
                fill_circle(pixmap, bcx, bcy, br, rgba(theme.urgent));
                let tw = engine.measure(&count, SPIKE_TEXT, s) / s;
                engine.draw_text(
                    pixmap,
                    &count,
                    (bcx / s - tw / 2.0) * s,
                    (bcy / s - SPIKE_TEXT.line_height / 2.0) * s,
                    SPIKE_TEXT,
                    s,
                    rgba(theme.bg),
                );
            }
        }
        Block::Speaker(rect) => {
            let device = &model.audio.output;
            let color = if device.available { rgba(theme.fg) } else { dimmed(theme.fg) };
            let (cx, cy) = chip_center(*rect, s);
            draw_speaker_icon(pixmap, cx, cy, s, color, device.volume, device.muted);
        }
        Block::Mic(rect) => {
            let device = &model.audio.mic;
            // F10 R1-1: a stale mic snapshot cannot back the mute slash.
            let stale = model.audio_mic_stale;
            let color = if device.available && !stale { rgba(theme.fg) } else { dimmed(theme.fg) };
            let muted = if stale { false } else { device.muted };
            let (cx, cy) = chip_center(*rect, s);
            draw_mic_icon(pixmap, cx, cy, s, color, muted);
        }
        Block::Tray(rect, key) => {
            let Some(chip_model) = model.tray.iter().find(|chip| &chip.key == key) else {
                return;
            };
            // The glyph draws in the chip's inner 18px box, like the
            // reference's `padding(3, 3)` tray buttons.
            let size_hint = (ICON * s).round().max(1.0) as u32;
            let Some(icon) = icons::resolve(&chip_model.icon_pixmaps, &chip_model.icon_name, size_hint)
            else {
                return;
            };
            draw_icon(
                pixmap,
                &icon,
                LayoutRect::new(rect.0 + CHIP_PAD, rect.1 + CHIP_PAD, ICON, ICON),
                s,
            );
        }
        Block::Logo(rect) => {
            // F16 T3 (S1) + S23: the reference OsIcon — the configured
            // logo first (kept only while it resolves), then the distro
            // logo from os-release LOGO and ID resolved through the icon
            // theme AND the unthemed XDG fallbacks (/usr/share/icons/
            // <name>.svg, pixmaps — where CachyOS ships cachyos.svg), and
            // only when nothing resolves the built-in glyph: never a
            // blank slot. A resolved `-symbolic` icon is a monochrome
            // template: it tints with the accent, original colours stay
            // for everything else.
            let size = (LOGO * s).round().max(1.0) as u32;
            let accent = rgba(theme.accent);
            let drawn = logo_candidates(
                &config.document.desktop.rail.logo,
                os_release_logo().as_deref(),
                os_release_id().as_deref(),
            )
            .iter()
            .find_map(|name| {
                icons::resolve(&[], name, size).map(|icon| tint_if_symbolic(icon, name, accent))
            });
            match drawn {
                Some(icon) => draw_icon(pixmap, &icon, LayoutRect::new(rect.0, rect.1, LOGO, LOGO), s),
                None => {
                    let (cx, cy) = chip_center(*rect, s);
                    draw_logo_glyph(pixmap, cx, cy, s, accent);
                }
            }
        }
        Block::LayoutChip(rect, code) => {
            let (x, y, w, h) = *rect;
            fill_rounded(
                pixmap,
                x * s,
                y * s,
                w * s,
                h * s,
                (PILL_RADIUS * s).min(h * s / 2.0),
                rgba(palette.pill),
            );
            let spec = mono_spec(config, LAYOUT_TEXT);
            draw_centered(
                pixmap,
                engine,
                code,
                x,
                y + (h - spec.line_height) / 2.0,
                w,
                &spec,
                s,
                rgba(theme.fg),
            );
        }
        Block::Dashboard(rect) => {
            // The hand-drawn calendar (the reference's x-office-calendar
            // glyph), shared with the clock's icon.
            let color = rgba(theme.fg);
            let (cx, cy) = chip_center(*rect, s);
            draw_calendar_glyph(pixmap, cx, cy, s, color);
        }
        Block::Status { rect, icons } => {
            // The reference's status pill: one pill-colored surface
            // carrying the indicators backed by real shell state —
            // speaker and mic always, battery and power profile while
            // their state exists (F18 T1).
            let (x, y, w, h) = *rect;
            fill_rounded(
                pixmap,
                x * s,
                y * s,
                w * s,
                h * s,
                (PILL_RADIUS * s).min(h * s / 2.0),
                rgba(palette.pill),
            );
            for (slot, icon) in icons.iter() {
                let (cx, cy) = chip_center(*icon, s);
                match slot {
                    StatusSlot::Speaker => {
                        let output = &model.audio.output;
                        let color =
                            if output.available { rgba(theme.fg) } else { dimmed(theme.fg) };
                        draw_speaker_icon(pixmap, cx, cy, s, color, output.volume, output.muted);
                    }
                    StatusSlot::Mic => {
                        // F10 R1-1: a stale mic snapshot cannot back the mute slash.
                        let device = &model.audio.mic;
                        let stale = model.audio_mic_stale;
                        let color = if device.available && !stale {
                            rgba(theme.fg)
                        } else {
                            dimmed(theme.fg)
                        };
                        let muted = if stale { false } else { device.muted };
                        draw_mic_icon(pixmap, cx, cy, s, color, muted);
                    }
                    StatusSlot::Bluetooth => {
                        // S5: the icon only exists while BlueZ and an
                        // adapter exist, so the glyph always draws real
                        // state: powered draws full ink, unpowered dim.
                        let Some(bluetooth) = model.bluetooth.as_ref() else {
                            continue;
                        };
                        let color = if bluetooth.powered {
                            rgba(theme.fg)
                        } else {
                            dimmed(theme.fg)
                        };
                        draw_bluetooth_icon(pixmap, cx, cy, s, color);
                    }
                    StatusSlot::Wifi => {
                        // S4: the icon only exists while NM and an
                        // adapter exist, so the glyph always draws real
                        // state: signal bars while connected, a full
                        // fan otherwise; disabled draws dimmed.
                        let Some(wifi) = model.wifi.as_ref() else {
                            continue;
                        };
                        let connected = wifi
                            .networks
                            .iter()
                            .find(|network| network.connected)
                            .map(|network| crate::wifi::signal_bars(network.strength))
                            .unwrap_or(0);
                        let bars = if wifi.enabled {
                            connected.max(1).min(4)
                        } else {
                            0
                        };
                        let color = if wifi.enabled { rgba(theme.fg) } else { dimmed(theme.fg) };
                        draw_wifi_icon(pixmap, cx, cy, s, color, rgba(palette.pill), bars);
                    }
                    StatusSlot::Battery => {
                        // S2: the icon only exists while a battery is
                        // present, so the glyph always draws real state.
                        let Some(battery) = model.battery else {
                            continue;
                        };
                        let fraction = (battery.percentage / 100.0).clamp(0.0, 1.0) as f32;
                        draw_battery_icon(
                            pixmap,
                            cx,
                            cy,
                            s,
                            rgba(theme.fg),
                            rgba(palette.pill),
                            rgba(theme.accent),
                            fraction,
                            battery.charging == crate::power::ChargeState::Charging,
                        );
                    }
                    StatusSlot::PowerProfile => {
                        // S3: the icon only exists while the daemon
                        // answers, so the glyph always draws the active
                        // profile's mark.
                        let Some(profiles) = model.power_profiles.as_ref() else {
                            continue;
                        };
                        draw_power_profile_icon(
                            pixmap,
                            cx,
                            cy,
                            s,
                            rgba(theme.fg),
                            &profiles.active,
                        );
                    }
                }
            }
        }
        Block::PowerButton(rect) => {
            // The session anchor: a pill with the shutdown glyph in accent
            // ink — an open ring and its stem.
            let (x, y, w, h) = *rect;
            fill_rounded(
                pixmap,
                x * s,
                y * s,
                w * s,
                h * s,
                (PILL_RADIUS * s).min(h * s / 2.0),
                rgba(palette.pill),
            );
            let color = rgba(theme.accent);
            let (cx, cy) = chip_center(*rect, s);
            stroke_arc(pixmap, cx, cy + 1.5 * s, 7.0 * s, -35.0, 215.0, 2.4 * s, color);
            stroke_polyline(pixmap, &[(cx, cy - 8.5 * s), (cx, cy - 1.5 * s)], 2.4 * s, color);
        }
        Block::SettingsGear(rect) => {
            // F17 T2: the same pill as the power button with the shared
            // gear glyph — the panel's opener from the desktop.
            let (x, y, w, h) = *rect;
            fill_rounded(
                pixmap,
                x * s,
                y * s,
                w * s,
                h * s,
                (PILL_RADIUS * s).min(h * s / 2.0),
                rgba(palette.pill),
            );
            let color = rgba(theme.accent);
            let (cx, cy) = chip_center(*rect, s);
            super::draw_gear_icon(pixmap, cx, cy, s, color);
        }
    }
}

/// The battery glyph (F18 T1, S2): an outlined body with its cap, a
/// level fill from the left at `fraction`, and a charging bolt in
/// accent ink. `pill` is the surface behind the glyph (the pill's own
/// fill), used to hollow the outline.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_battery_icon(
    pixmap: &mut tiny_skia::Pixmap,
    cx: f32,
    cy: f32,
    s: f32,
    color: [u8; 4],
    pill: [u8; 4],
    accent: [u8; 4],
    fraction: f32,
    charging: bool,
) {
    // Body 14x9 rounded, cap 2x4 — the reference's symbolic battery.
    fill_rounded(pixmap, cx - 8.0 * s, cy - 4.5 * s, 16.0 * s, 9.0 * s, 2.5 * s, color);
    fill_rounded(pixmap, cx + 8.0 * s, cy - 2.0 * s, 2.5 * s, 4.0 * s, 1.0 * s, color);
    // Hollow the body so the outline reads; then fill the level from
    // the left edge of the interior.
    fill_rounded(pixmap, cx - 6.5 * s, cy - 3.0 * s, 13.0 * s, 6.0 * s, 1.5 * s, pill);
    let fill_w = 11.0 * fraction;
    if fill_w > 0.6 {
        fill_rounded(pixmap, cx - 5.5 * s, cy - 2.0 * s, fill_w * s, 4.0 * s, 1.0 * s, color);
    }
    if charging {
        // The bolt: a zigzag over the interior, accent ink (the power
        // button's stroke width, the shell's charging convention).
        stroke_polyline(
            pixmap,
            &[
                (cx - 0.5 * s, cy - 2.5 * s),
                (cx + 1.5 * s, cy - 0.2 * s),
                (cx + 0.3 * s, cy - 0.2 * s),
                (cx + 2.0 * s, cy + 2.5 * s),
            ],
            1.6 * s,
            accent,
        );
    }
}

/// The power-profile glyph (F18 T1, S3): one hand-drawn mark per
/// profile — the bolt for performance, level bars for balanced, a leaf
/// for power-saver — and a plain ring for any name the daemon invents
/// beyond the three.
pub(crate) fn draw_power_profile_icon(
    pixmap: &mut tiny_skia::Pixmap,
    cx: f32,
    cy: f32,
    s: f32,
    color: [u8; 4],
    active: &str,
) {
    match active {
        "performance" => {
            stroke_polyline(
                pixmap,
                &[
                    (cx + 1.5 * s, cy - 7.0 * s),
                    (cx - 2.5 * s, cy + 0.5 * s),
                    (cx + 0.2 * s, cy + 0.5 * s),
                    (cx - 1.5 * s, cy + 7.0 * s),
                ],
                2.2 * s,
                color,
            );
        }
        "balanced" => {
            // Three level bars: short over full over short — the shell's
            // "middle of the road" mark.
            fill_rounded(pixmap, cx - 4.0 * s, cy - 6.0 * s, 8.0 * s, 2.2 * s, 1.1 * s, color);
            fill_rounded(pixmap, cx - 7.0 * s, cy - 1.1 * s, 14.0 * s, 2.2 * s, 1.1 * s, color);
            fill_rounded(pixmap, cx - 4.0 * s, cy + 3.8 * s, 8.0 * s, 2.2 * s, 1.1 * s, color);
        }
        "power-saver" => {
            // A leaf: two complementary arcs forming a lens along the
            // vertical diagonal, with a short stem at the bottom.
            stroke_arc(pixmap, cx + 3.0 * s, cy + 1.5 * s, 6.0 * s, -135.0, 45.0, 2.0 * s, color);
            stroke_arc(pixmap, cx - 3.0 * s, cy - 1.5 * s, 6.0 * s, 45.0, 225.0, 2.0 * s, color);
            stroke_polyline(
                pixmap,
                &[(cx - 3.5 * s, cy + 5.0 * s), (cx - 6.5 * s, cy + 7.0 * s)],
                1.8 * s,
                color,
            );
        }
        _ => {
            // An unknown profile name: an honest plain ring.
            stroke_arc(pixmap, cx, cy, 6.0 * s, 0.0, 360.0, 2.2 * s, color);
        }
    }
}

fn chip_center(rect: Rect, s: f32) -> (f32, f32) {
    ((rect.0 + rect.2 / 2.0) * s, (rect.1 + rect.3 / 2.0) * s)
}

/// The Wi-Fi glyph (F18 T2, S4): the reference's symbolic Wi-Fi fan —
/// a dot with up to three arcs. `bars` (0..=4, the panel's own signal
/// count) draws that many arc levels; 0 draws the dot alone (the
/// radio-off mark, dimmed by the caller).
pub(crate) fn draw_wifi_icon(
    pixmap: &mut tiny_skia::Pixmap,
    cx: f32,
    cy: f32,
    s: f32,
    color: [u8; 4],
    _pill: [u8; 4],
    bars: usize,
) {
    // The dot: the base every level rides (screen y grows down, so the
    // fan opens upward around 270°).
    let base_y = cy + 5.0 * s;
    fill_circle(pixmap, cx, base_y, 1.6 * s, color);
    let levels = bars.saturating_sub(1).min(3);
    for level in 0..levels {
        let radius = (4.0 + level as f32 * 3.5) * s;
        let half = (40.0 + level as f32 * 5.0).min(70.0);
        stroke_arc(pixmap, cx, base_y, radius, 270.0 - half, 270.0 + half, 2.0 * s, color);
    }
}

/// The hand-drawn calendar (the reference's calendar_month): body,
/// binding rings and a date divider — the clock icon's and the
/// dashboard button's shared glyph.
/// The Bluetooth rune (F18 T3, S5): the berkanan ᛒ the logo is —
/// vertical stem with two right-pointing half-bows.
pub(crate) fn draw_bluetooth_icon(pixmap: &mut tiny_skia::Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    stroke_polyline(
        pixmap,
        &[(cx, cy - 8.0 * s), (cx, cy + 8.0 * s)],
        1.8 * s,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx, cy - 8.0 * s), (cx + 6.0 * s, cy - 3.5 * s), (cx - 4.5 * s, cy + 8.0 * s)],
        1.8 * s,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx + 6.0 * s, cy + 3.5 * s), (cx - 4.5 * s, cy - 8.0 * s)],
        1.8 * s,
        color,
    );
}

fn draw_calendar_glyph(pixmap: &mut tiny_skia::Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    stroke_polyline(
        pixmap,
        &[
            (cx - 8.0 * s, cy - 5.0 * s),
            (cx + 8.0 * s, cy - 5.0 * s),
            (cx + 8.0 * s, cy + 7.0 * s),
            (cx - 8.0 * s, cy + 7.0 * s),
            (cx - 8.0 * s, cy - 5.0 * s),
        ],
        1.6 * s,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx - 4.0 * s, cy - 8.0 * s), (cx - 4.0 * s, cy - 3.0 * s)],
        1.6 * s,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx + 4.0 * s, cy - 8.0 * s), (cx + 4.0 * s, cy - 3.0 * s)],
        1.6 * s,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx - 8.0 * s, cy - 1.0 * s), (cx + 8.0 * s, cy - 1.0 * s)],
        1.6 * s,
        color,
    );
}

/// The desktop_windows stand-in for a rail with no focused window: a
/// monitor — screen, neck and foot — with the shell's other hand-drawn
/// glyph weights.
fn draw_desktop_glyph(pixmap: &mut tiny_skia::Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    stroke_polyline(
        pixmap,
        &[
            (cx - 8.0 * s, cy - 6.0 * s),
            (cx + 8.0 * s, cy - 6.0 * s),
            (cx + 8.0 * s, cy + 3.0 * s),
            (cx - 8.0 * s, cy + 3.0 * s),
            (cx - 8.0 * s, cy - 6.0 * s),
        ],
        1.6 * s,
        color,
    );
    stroke_polyline(pixmap, &[(cx, cy + 3.0 * s), (cx, cy + 7.0 * s)], 1.6 * s, color);
    stroke_polyline(
        pixmap,
        &[(cx - 4.0 * s, cy + 7.0 * s), (cx + 4.0 * s, cy + 7.0 * s)],
        1.6 * s,
        color,
    );
}

/// The built-in logo glyph (F16 T3): a terminal prompt — a rounded
/// frame, a `>` chevron and its cursor line — drawn with the shell's
/// other hand-drawn weights, in accent ink. The slot that shows when
/// neither the configured logo nor the distro logo resolves.
fn draw_logo_glyph(pixmap: &mut tiny_skia::Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    stroke_polyline(
        pixmap,
        &[
            (cx - 8.0 * s, cy + 2.0 * s),
            (cx - 8.0 * s, cy - 7.0 * s),
            (cx + 8.0 * s, cy - 7.0 * s),
            (cx + 8.0 * s, cy + 7.0 * s),
            (cx - 4.0 * s, cy + 7.0 * s),
            (cx - 8.0 * s, cy + 3.0 * s),
        ],
        1.6 * s,
        color,
    );
    stroke_polyline(
        pixmap,
        &[
            (cx - 4.5 * s, cy - 2.5 * s),
            (cx - 1.0 * s, cy + 0.5 * s),
            (cx - 4.5 * s, cy + 3.5 * s),
        ],
        1.6 * s,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx + 1.5 * s, cy + 3.5 * s), (cx + 5.5 * s, cy + 3.5 * s)],
        1.6 * s,
        color,
    );
}

/// The logo's icon-name candidates, in the reference OsIcon order: the
/// configured `[desktop.rail] logo` first (kept only while something
/// resolves it — a miss simply falls through), then the distro logo from
/// os-release `LOGO` and `ID` (S23) — empties and duplicates dropped
/// (paint draws the built-in glyph when every candidate misses).
fn logo_candidates(configured: &str, os_logo: Option<&str>, os_id: Option<&str>) -> Vec<String> {
    let mut candidates = Vec::new();
    if !configured.is_empty() {
        candidates.push(configured.to_string());
    }
    for candidate in [os_logo, os_id].into_iter().flatten() {
        if !candidates.iter().any(|existing| existing == candidate) {
            candidates.push(candidate.to_string());
        }
    }
    candidates
}

/// S23: a `-symbolic` icon is a monochrome template — its original ink
/// (near-black) vanishes on the dark paper — so it tints with the rail's
/// accent, alpha preserved for the antialiased edges. Anything else keeps
/// its original colours: the distro logo draws as its designers made it,
/// legible on both papers.
fn tint_if_symbolic(icon: tiny_skia::Pixmap, name: &str, tint: [u8; 4]) -> tiny_skia::Pixmap {
    if !name.ends_with("-symbolic") {
        return icon;
    }
    let mut tinted = icon;
    for pixel in tinted.pixels_mut() {
        let straight = pixel.demultiply();
        let alpha = straight.alpha();
        if alpha == 0 {
            continue;
        }
        let premultiply = |channel: u8| ((channel as u16 * alpha as u16 + 127) / 255) as u8;
        if let Some(tinted_pixel) = PremultipliedColorU8::from_rgba(
            premultiply(tint[0]),
            premultiply(tint[1]),
            premultiply(tint[2]),
            alpha,
        ) {
            *pixel = tinted_pixel;
        }
    }
    tinted
}

/// Reads `/etc/os-release` (the reference SysInfo's FileView rule: once
/// per process). A missing file answers nothing — the candidate list
/// just gets shorter.
fn read_os_release() -> Option<String> {
    std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .ok()
}

/// The `LOGO=` value of `/etc/os-release`, read once per process.
fn os_release_logo() -> Option<String> {
    static LOGO: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LOGO
        .get_or_init(|| read_os_release().and_then(|text| parse_os_release_logo(&text)))
        .clone()
}

/// The `ID=` value of `/etc/os-release`, read once per process (S23: the
/// second distro-logo candidate for installs whose `LOGO=` is missing or
/// does not resolve).
fn os_release_id() -> Option<String> {
    static ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ID.get_or_init(|| read_os_release().and_then(|text| parse_os_release_id(&text)))
        .clone()
}

/// Parses one `KEY=value` line out of os-release text: double quotes
/// stripped, first match wins. Pure so tests pin it.
fn parse_os_release_key(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))
        .map(|value| value.trim().trim_matches(['\'', '"']).to_string())
        .filter(|value| !value.is_empty())
}

/// Parses `LOGO=` out of os-release text. Pure so tests pin it.
fn parse_os_release_logo(text: &str) -> Option<String> {
    parse_os_release_key(text, "LOGO=")
}

/// Parses `ID=` out of os-release text (`ID_LIKE` never matches: the key
/// prefix must be exact). Pure so tests pin it.
fn parse_os_release_id(text: &str) -> Option<String> {
    parse_os_release_key(text, "ID=")
}

/// Draws `text` centered in a box of `box_w` logical px with its line box
/// at `y` (all logical; the text engine works in buffer pixels).
fn draw_centered(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    text: &str,
    x: f32,
    y: f32,
    box_w: f32,
    spec: &TextSpec,
    s: f32,
    color: [u8; 4],
) {
    let width = engine.measure(text, *spec, s) / s;
    let tx = (x + (box_w - width) / 2.0) * s;
    engine.draw_text(pixmap, text, tx, y * s, *spec, s, color);
}

/// Elides `text` with a trailing ellipsis until it measures within `max`
/// at `scale` (the rotated title's `Elide::End`). Text that already fits
/// comes back untouched.
fn fit_title(engine: &mut TextEngine, text: &str, spec: TextSpec, scale: f32, max: f32) -> String {
    if engine.measure(text, spec, scale) <= max {
        return text.to_string();
    }
    // A two-pixel margin keeps the ellipsis inside the box.
    let limit = (max - 2.0).max(1.0);
    let chars: Vec<char> = text.chars().collect();
    // Longest prefix that still leaves the ellipsis replacing something.
    let mut lo = 0usize;
    let mut hi = chars.len().saturating_sub(2);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        if engine.measure(&candidate, spec, scale) <= limit {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut fitted: String = chars[..lo].iter().collect();
    fitted.push('…');
    fitted
}

/// Draws the title reading downward (S10 — the reference's
/// `rotate_layout(Quarter::Clockwise)`, restored over T6's
/// counter-clockwise read: the label is the app name and the
/// reference image's rail reads it top to bottom). The line renders
/// into a scratch pixmap and lands rotated 90° clockwise,
/// top-aligned in its box: the first letter at the top, the glyphs'
/// tops facing the column's right edge.
fn draw_rotated_title(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    config: &BarConfig,
    s: f32,
    rect: Rect,
    text: &str,
    color: [u8; 4],
) {
    let spec = sans_spec(config, TITLE_SIZE);
    let fitted = fit_title(engine, text, spec, s, rect.3);
    if fitted.is_empty() {
        return;
    }
    let w = engine.measure(&fitted, spec, s).ceil().max(1.0) as u32;
    let h = (spec.line_height * s).ceil().max(1.0) as u32;
    let Some(mut scratch) = tiny_skia::Pixmap::new(w, h) else {
        return;
    };
    engine.draw_text(&mut scratch, &fitted, 0.0, 0.0, spec, s, color);
    // The line's height becomes the column: center the line box in the
    // 20px column, top-aligned so the title starts at the box's top.
    let dx = ((rect.0 + (rect.2 - spec.line_height * s) / 2.0) * s).round() as i32;
    let dy = (rect.1 * s).round() as i32;
    blit_rotated_cw(pixmap, &scratch, dx, dy);
}

/// Alpha-over blits `src` into `dst` at (`dx`, `dy`), rotated 90°
/// clockwise: source pixel (x, y) lands at (dx + sh - 1 - y, dy + x),
/// so the line reads top to bottom and the glyphs' tops face right.
/// Both pixmaps hold premultiplied RGBA, the standard over operator per
/// channel.
fn blit_rotated_cw(dst: &mut tiny_skia::Pixmap, src: &tiny_skia::Pixmap, dx: i32, dy: i32) {
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let (dw, dh) = (dst.width() as i32, dst.height() as i32);
    let source = src.data();
    let target = dst.data_mut();
    for sy in 0..sh {
        for sx in 0..sw {
            let so = ((sy * sw + sx) * 4) as usize;
            let alpha = source[so + 3] as u32;
            if alpha == 0 {
                continue;
            }
            let px = dx + (sh - 1 - sy);
            let py = dy + sx;
            if px < 0 || py < 0 || px >= dw || py >= dh {
                continue;
            }
            let to = ((py * dw + px) * 4) as usize;
            let inv = 255 - alpha;
            for channel in 0..3 {
                let under = target[to + channel] as u32;
                let blended = source[so + channel] as u32 + (under * inv + 127) / 255;
                target[to + channel] = blended.min(255) as u8;
            }
            let under_alpha = target[to + 3] as u32;
            target[to + 3] = (alpha + (under_alpha * inv + 127) / 255).min(255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        blit_rotated_cw, fit_title, layout_rail, logo_candidates, paint_rail,
        parse_os_release_id, parse_os_release_logo, plan, rgba, sans_spec, tint_if_symbolic,
        Block, RailItem, RailLayout, RailTarget, StatusSlot, TITLE_SIZE,
    };
    use crate::audio::{AudioState, Device, DeviceState};
    use crate::desktop::profile;
    use crate::icons::IconPixmap;
    use crate::media::{PlaybackStatus, PlayerState, TrackMeta};
    use crate::render::{BarModel, Rect};

    // Reference measurements (pinned bar.rs @ 5bed682, verified against
    // preview.jpg): rail 60, pill 40 wide, slots 28 at a 31 pitch, logo 22
    // over a 14 gap, clock icon 18 + 4 pad, digit lines 19 with gap 2,
    // date lines 18/16, title box 20 wide and up to 150 tall, status pill
    // 40x42, power button 40x40.
    const RAIL_W: f32 = 60.0;
    const PAD: f32 = 14.0;
    const PILL_W: f32 = 40.0;
    const SLOT: f32 = 28.0;
    const CHIP: f32 = 24.0;

    fn config() -> crate::render::BarConfig {
        let doc = profile::document().expect("the Ink preset parses");
        crate::render::BarConfig::new(doc).expect("the preset resolves")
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

    /// Five workspaces (1 focused, 1 urgent), 10:30, one playing track,
    /// one tray icon, live audio — everything the rail can show at once.
    fn full_model() -> BarModel {
        BarModel {
system: None,
            workspaces: vec![
                crate::render::WsChip { label: "1".into(), focused: true, urgent: false },
                crate::render::WsChip { label: "2".into(), focused: false, urgent: true },
                crate::render::WsChip { label: "3".into(), focused: false, urgent: false },
                crate::render::WsChip { label: "4".into(), focused: false, urgent: false },
                crate::render::WsChip { label: "5".into(), focused: false, urgent: false },
            ],
            focused_app: String::new(),
            focused_app_title: String::new(),
            focused_app_icon: None,
            today: None,
            notif_unseen: 3,
            notif_center: None,
            time_text: "10:30".into(),
            date_text: "lun 25 dic".into(),
            popup_open: false,
            brightness: 100.0,
            hover_hora: false,
            hover_button: None,
            tray: vec![crate::render::TrayChip {
                key: "nm-applet".into(),
                icon_pixmaps: vec![IconPixmap::new(
                    9,
                    9,
                    (0..81).flat_map(|_| [200u8, 60, 60, 255]).collect(),
                )
                .expect("9x9 pixmap")],
                icon_name: "network-wireless-symbolic".into(),
            }],
            audio: AudioState { output: device(0.75, false), mic: device(0.5, true), ..Default::default() },
            media: vec![PlayerState {
                identity: "mpd".into(),
                bus_name: "org.mpris.MediaPlayer2.mpd".into(),
                owner: ":1.2".into(),
                status: PlaybackStatus::Playing,
                track: TrackMeta {
                    title: "Ink".into(),
                    artists: vec![],
                    album: String::new(),
                    art_url: String::new(),
                    length_micros: None,
                    track_id: None,
                },
                position_micros: None,
                can_play: true,
                can_pause: true,
                can_go_next: true,
                can_go_previous: true,
                can_seek: false,
            }],
            media_art: None,
            spectrum: None,
            audio_mic_stale: false,
            audio_panel: None,
            output_bars: Vec::new(),
            settings: None,
            ..Default::default()
        }
    }

    fn quiet_model() -> BarModel {
        let mut model = full_model();
        model.media.clear();
        model.notif_unseen = 0;
        model.tray.clear();
        model
    }

    fn item<'a>(layout: &'a RailLayout, module: &str, index: usize) -> &'a RailItem {
        let found = layout
            .items
            .iter()
            .filter(|item| item.module == module)
            .nth(index)
            .unwrap_or_else(|| panic!("no rail item {module}[{index}]"));
        found
    }

    fn rect_of(layout: &RailLayout, module: &str, index: usize) -> Rect {
        item(layout, module, index).rect
    }

    /// The preset document with every optional slot switched off: the
    /// compatibility shape (existing groups and module geometry only).
    fn bare_config() -> crate::render::BarConfig {
        bare_config_of(profile::document().expect("the Ink preset parses"))
    }

    /// The F15 composition: the old preset groups (media under the
    /// clock, bell and loose audio chips in the bottom group) with the
    /// optional slots off and the F15 dated clock. This config never
    /// asked for focused_app in the rail, so its geometry stays exactly
    /// the F15 shape; a config that declares it gains the S3 column.
    fn legacy_config() -> crate::render::BarConfig {
        let mut doc = profile::document().expect("the Ink preset parses");
        doc.desktop.rail.groups = vec![
            crate::desktop::RailGroup {
                name: "workspaces".into(),
                modules: vec!["workspaces".into()],
            },
            crate::desktop::RailGroup {
                name: "clock".into(),
                modules: vec!["clock".into(), "media".into()],
            },
            crate::desktop::RailGroup {
                name: "system".into(),
                modules: vec!["notifications".into(), "audio".into(), "tray".into()],
            },
        ];
        doc.desktop.rail.show_date = true; // the F15 clock always drew the date
        bare_config_of(doc)
    }

    fn bare_config_of(doc: crate::config::Document) -> crate::render::BarConfig {
        let mut doc = doc;
        doc.desktop.rail.logo.clear();
        doc.desktop.rail.dashboard = false;
        doc.desktop.rail.layout_code.clear();
        doc.desktop.rail.status = false;
        doc.desktop.rail.settings = false; // F17 T2: the compatibility shape
        doc.desktop.rail.power = false;
        doc.desktop.rail.min_workspaces = 0;
        crate::render::BarConfig::new(doc).expect("resolves")
    }

    fn blocks_of(config: &crate::render::BarConfig, model: &BarModel, height: f32) -> Vec<Block> {
        plan(config, model, height).1
    }

    /// The status pill from one plan's blocks — the pill rect plus its
    /// icon slots (slot kind + glyph rect, top to bottom), or `None`
    /// when the pill is compacted away.
    fn status_block(blocks: &[Block]) -> Option<(Rect, Vec<(StatusSlot, Rect)>)> {
        blocks.iter().find_map(|block| match block {
            Block::Status { rect, icons } => Some((*rect, icons.clone())),
            _ => None,
        })
    }

    /// The status pill's hit targets, in pill order.
    fn status_targets(layout: &RailLayout) -> Vec<RailTarget> {
        layout
            .items
            .iter()
            .filter(|item| item.module == "status")
            .map(|item| item.target.clone())
            .collect()
    }

    fn ws_model(count: usize) -> BarModel {
        let mut model = quiet_model();
        model.workspaces = (0..count)
            .map(|index| crate::render::WsChip {
                label: format!("{}", index + 1),
                focused: index == 0,
                urgent: false,
            })
            .collect();
        model
    }

    fn tray_model(count: usize) -> BarModel {
        let mut model = quiet_model();
        model.workspaces = ws_model(5).workspaces;
        model.tray = (0..count)
            .map(|index| crate::render::TrayChip {
                key: format!("t{index}"),
                icon_pixmaps: Vec::new(),
                icon_name: "network-wireless-symbolic".into(),
            })
            .collect();
        model
    }

    // -------------------------------------------------------------------
    // Layout: reference geometry, heights and the space-between groups
    // -------------------------------------------------------------------

    #[test]
    fn layout_matches_reference_metrics_at_1080() {
        let config = config();
        let model = full_model();
        let layout = layout_rail(&config, &model, 1080.0);
        assert_eq!(layout.width, RAIL_W);
        assert_eq!(layout.height, 1080.0);

        // The reference entries order: logo, workspaces, spacer, active
        // window, spacer, tray, clock, statusIcons, settings gear, power.
        // Group heights: workspaces 200 (logo 22 + gap 14 + pill 164);
        // window 176 (icon 18 + gap 8 + the 150px rotated title); system
        // 280 (tray 24 + 12 + clock 62 + 12 + status pill 66 + 12 + gear
        // 40 + 12 + power 40). Fixed = 28 pads + 656 content; the two
        // inter-group gaps split the free 396 evenly.
        let gap = (1080.0 - 28.0 - 200.0 - 176.0 - 280.0) / 2.0;
        assert_eq!(gap, 198.0);

        // The logo tops the rail: a 22px block, no hit item (the
        // reference logo is not a button).
        let blocks = blocks_of(&config, &model, 1080.0);
        let logo = blocks
            .iter()
            .find_map(|block| match block {
                Block::Logo(rect) => Some(*rect),
                _ => None,
            })
            .expect("the logo block renders");
        assert_eq!(logo, (19.0, 14.0, 22.0, 22.0));
        // F16 T3: the logo is a button now — its hit carries the
        // launcher toggle and rides the drawn block exactly.
        let logo_hit = layout
            .items
            .iter()
            .find(|item| item.module == "logo")
            .expect("the logo carries its launcher hit");
        assert_eq!(logo_hit.target, RailTarget::Launcher);
        assert_eq!(logo_hit.rect, logo);

        // Workspaces pill: five 28px slots at a 31 pitch inside a pill
        // that is pill-x + 6 at the left, below the logo block. Item 0 is
        // the first slot.
        let slot0 = rect_of(&layout, "workspaces", 0);
        assert_eq!(slot0, (16.0, 56.0, SLOT, SLOT));
        assert_eq!(
            layout.items.iter().filter(|item| item.module == "workspaces").count(),
            5,
            "one hit per workspace"
        );
        // Slots at a 31 pitch inside the pill's 6px padding.
        for (index, _) in model.workspaces.iter().enumerate() {
            let slot = item(&layout, "workspaces", index);
            assert_eq!(
                slot.rect,
                (16.0, 56.0 + SLOT * index as f32 + 3.0 * index as f32, SLOT, SLOT),
                "slot {index}"
            );
            assert_eq!(slot.target, RailTarget::Workspace { index }, "slot {index}");
            assert_eq!(slot.group, 0);
        }

        // The active-window column rides alone in the middle group: the
        // icon on top, the rotated title box under it, one hit for the
        // whole column. full_model focuses nothing, so the title is
        // exactly "Desktop".
        let app = rect_of(&layout, "focused_app", 0);
        assert_eq!(app, (20.0, 14.0 + 200.0 + gap, 20.0, 176.0));
        assert_eq!(item(&layout, "focused_app", 0).group, 1);
        assert_eq!(item(&layout, "focused_app", 0).target, RailTarget::ActiveWindow);
        let app_block = blocks.iter().find_map(|block| match block {
            Block::FocusedApp { icon, title, .. } => Some((*icon, title.clone())),
            _ => None,
        });
        let (icon, title) = app_block.expect("the active-window column renders");
        assert_eq!(icon, (21.0, app.1, 18.0, 18.0));
        let (title_rect, title_text) = title.expect("the Desktop title renders");
        assert_eq!(title_rect, (20.0, app.1 + 26.0, 20.0, 150.0));
        assert_eq!(title_text, "Desktop");

        // System: tray chip, clock, then the reference's bottom slots
        // (status pill with speaker over mic, power) — 24px chips, 12
        // between modules — ending at the bottom pad.
        let tray = rect_of(&layout, "tray", 0);
        assert_eq!(tray, (18.0, app.1 + 176.0 + gap, CHIP, CHIP));
        assert_eq!(item(&layout, "tray", 0).target, RailTarget::Tray { key: "nm-applet".into() });
        let clock = rect_of(&layout, "clock", 0);
        assert_eq!(clock, (10.0, tray.1 + 24.0 + 12.0, PILL_W, 62.0));
        assert_eq!(item(&layout, "clock", 0).target, RailTarget::Clock);
        assert_eq!(item(&layout, "clock", 0).group, 2);
        // The status pill: one surface, one hit per icon (speaker over
        // mic), the two halves tiling the pill's interior.
        let status_block = blocks.iter().find_map(|block| match block {
            Block::Status { rect, icons } => Some((*rect, icons.clone())),
            _ => None,
        });
        let (status, icons) = status_block.expect("the status pill renders");
        assert_eq!(status, (10.0, clock.1 + 62.0 + 12.0, 40.0, 66.0));
        let speaker = icons[0].1;
        let mic = icons[1].1;
        assert_eq!(speaker, (21.0, status.1 + 12.0, 18.0, 18.0));
        assert_eq!(mic, (21.0, status.1 + 36.0, 18.0, 18.0));
        assert_eq!(rect_of(&layout, "status", 0), (10.0, status.1, 40.0, 33.0));
        assert_eq!(rect_of(&layout, "status", 1), (10.0, status.1 + 33.0, 40.0, 33.0));
        assert_eq!(item(&layout, "status", 0).group, 2);
        assert_eq!(
            item(&layout, "status", 0).target,
            RailTarget::Audio { device: Device::Output }
        );
        assert_eq!(
            item(&layout, "status", 1).target,
            RailTarget::Audio { device: Device::Mic }
        );
        // The settings gear (F17 T2) rides between the status pill and
        // the power button: the panel's opener from the desktop.
        let gear = rect_of(&layout, "settings", 0);
        assert_eq!(gear, (10.0, status.1 + 66.0 + 12.0, 40.0, 40.0));
        assert_eq!(item(&layout, "settings", 0).target, RailTarget::Settings);
        assert_eq!(item(&layout, "settings", 0).group, 2);
        let power = rect_of(&layout, "power", 0);
        assert_eq!(power, (10.0, gear.1 + 40.0 + 12.0, 40.0, 40.0));
        assert_eq!(item(&layout, "power", 0).target, RailTarget::Session);
        // The whole rail ends exactly at the bottom pad.
        let bottom = layout.items.iter().map(|i| i.rect.1 + i.rect.3).fold(0.0, f32::max);
        assert_eq!(bottom, 1080.0 - PAD);

        // The preset's rail drops the modules that moved off it: media
        // stays in the dashboard, the bell lives at the corner, the
        // dashboard button is off (the clock carries the calendar).
        for absent in ["media", "notifications", "dashboard"] {
            assert!(
                !layout.items.iter().any(|item| item.module == absent),
                "{absent} left the preset rail"
            );
        }
    }

    #[test]
    fn legacy_geometry_without_optional_slots() {
        // Differential: the F15 composition — focused_app beside the
        // pill, media under the clock, bell/loose audio chips in the
        // bottom group — keeps its slice-1 geometry exactly, so existing
        // configs that declare those modules keep rendering. The media
        // column's rotated title is the module's own reference behavior.
        let config = legacy_config();
        let model = full_model();
        let layout = layout_rail(&config, &model, 1080.0);
        assert_eq!(rect_of(&layout, "workspaces", 0), (16.0, 20.0, 28.0, 28.0));
        let clock = rect_of(&layout, "clock", 0);
        // Groups: pill 164; clock 102 + 12 + media column 174; system 128.
        let gap = (1080.0 - 28.0 - 164.0 - 288.0 - 128.0) / 2.0;
        assert_eq!(clock, (10.0, 14.0 + 164.0 + gap, 40.0, 102.0));
        assert_eq!(gap, 236.0);
        assert_eq!(rect_of(&layout, "media", 0), (20.0, clock.1 + 114.0, 20.0, 174.0));
        let bell = rect_of(&layout, "notifications", 0);
        assert_eq!(bell, (18.0, clock.1 + 288.0 + gap, 24.0, 24.0));
        assert_eq!(rect_of(&layout, "tray", 0), (18.0, 1042.0, 24.0, 24.0));
        // No reference slots: no dashboard/status/power items, no logo.
        for absent in ["dashboard", "status", "power", "layout"] {
            assert!(
                !layout.items.iter().any(|item| item.module == absent),
                "{absent} renders while the slot is off"
            );
        }
        assert!(blocks_of(&config, &model, 1080.0)
            .iter()
            .all(|block| !matches!(block, Block::Logo(_) | Block::PowerButton(_))));
    }

    #[test]
    fn the_layout_chip_renders_only_when_configured() {
        // No layout state is tracked yet: the chip is a configured label,
        // never invented. Off = nothing; on = a 40x30 pill with the code.
        let config = config();
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        assert!(!layout.items.iter().any(|item| item.module == "layout"));

        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.layout_code = "us".into();
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        // The chip follows the clock in the bottom cluster: a 40x30
        // pill, hit target reserved for T4/T5 layout switching.
        let clock = rect_of(&layout, "clock", 0);
        let chip = rect_of(&layout, "layout", 0);
        assert_eq!(chip, (10.0, clock.1 + 62.0 + 12.0, 40.0, 30.0));
        assert_eq!(item(&layout, "layout", 0).target, RailTarget::Layout);
    }

    #[test]
    fn heights_720_800_1080_keep_space_between() {
        let config = config();
        let model = quiet_model();
        // quiet_model: no tray, no note → system = clock + status pill
        // + power.
        for height in [720.0, 800.0, 1080.0] {
            let layout = layout_rail(&config, &model, height);
            let groups = |module: &str| rect_of(&layout, module, 0).1;
            // The workspaces item is the first slot: the pill starts one
            // pill-pad above it and the logo (22 + 14 gap) tops the
            // group.
            let pill_y = groups("workspaces") - 6.0;
            let app_y = groups("focused_app");
            let clock_y = groups("clock");
            // Bottom cluster: clock 62 + 12 + status pill 66 + 12 +
            // settings gear 40 + 12 + power 40.
            assert_eq!(pill_y, PAD + 36.0, "logo tops the pill at {height}");
            assert_eq!(clock_y + 244.0, height - PAD, "power ends at the pad at {height}");
            // Equal gaps: the free space splits evenly between the two
            // inter-group gaps (reference Spacers).
            let top = PAD + 200.0;
            assert_eq!(app_y - top, clock_y - (app_y + 176.0), "equal gaps at {height}");
            assert!(app_y - top >= 0.0, "non-negative gap at {height}");
        }
    }

    #[test]
    fn the_media_hit_captures_the_drawn_player() {
        // F15 T4: a media press must command the EXACT player the drawn
        // column rendered — identity and owner captured at layout time,
        // capability-gated (the panel's never-retarget rule). The routing
        // unit maps this payload to one backend command, verbatim. The
        // media module left the preset's rail, so this composes it the
        // legacy way.
        let legacy = legacy_config();
        let layout = layout_rail(&legacy, &full_model(), 1080.0);
        assert_eq!(
            item(&layout, "media", 0).target,
            RailTarget::Media {
                identity: "mpd".into(),
                owner: ":1.2".into(),
                status: PlaybackStatus::Playing,
                can_pause: true,
            }
        );
        // Nothing playing: no media item at all, so nothing to route —
        // a paused player draws nothing and must not capture either.
        let mut paused = full_model();
        paused.media[0].status = PlaybackStatus::Paused;
        let layout = layout_rail(&legacy, &paused, 1080.0);
        assert!(layout.items.iter().all(|item| item.module != "media"));
    }

    #[test]
    fn rail_width_knob_moves_the_column() {
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.width = 48;
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &full_model(), 1080.0);
        assert_eq!(layout.width, 48.0);
        // The workspaces item is the first slot: pill x + pill pad.
        assert_eq!(rect_of(&layout, "workspaces", 0).0, 10.0);
        assert_eq!(rect_of(&layout, "clock", 0).0, 4.0);
        assert_eq!(rect_of(&layout, "tray", 0).0, 12.0);

        // Below the pill width the column clamps to the rail edge
        // instead of going negative (32 is the config floor).
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.width = 32;
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &full_model(), 1080.0);
        assert_eq!(rect_of(&layout, "workspaces", 0).0, 6.0);
        assert_eq!(rect_of(&layout, "clock", 0).0, 0.0);
        assert_eq!(rect_of(&layout, "tray", 0).0, 4.0);
    }

    #[test]
    fn group_configuration_changes_the_layout() {
        let doc = profile::document().expect("preset parses");
        let mut doc = doc;
        doc.desktop.rail.groups.truncate(1);
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        // One group: no gaps to distribute, it sits at the top pad. The
        // logo tops the group and the bottom slots join it (first and
        // last rendered group are the same). The workspaces item is the
        // first slot (pill x + pill pad).
        assert_eq!(rect_of(&layout, "workspaces", 0), (16.0, 56.0, 28.0, 28.0));
        assert!(layout.items.iter().all(|item| item.group == 0));
        // The reference slots follow the workspaces inside the one group
        // (the dashboard button stays off in the preset).
        let pill_bottom = rect_of(&layout, "workspaces", 0).1 - 6.0 + 164.0;
        let status = blocks_of(&config, &quiet_model(), 1080.0)
            .iter()
            .find_map(|block| match block {
                Block::Status { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("the status pill renders");
        assert_eq!(status, (10.0, pill_bottom + 12.0, 40.0, 66.0));
        assert_eq!(
            item(&layout, "status", 0).target,
            RailTarget::Audio { device: Device::Output }
        );
        let power = rect_of(&layout, "power", 0);
        assert_eq!(power, (10.0, status.1 + 66.0 + 12.0 + 40.0 + 12.0, 40.0, 40.0));
        assert_eq!(item(&layout, "power", 0).target, RailTarget::Session);

        // The dashboard button stays supported for configs that turn it
        // on: it joins ahead of the status pill.
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.groups.truncate(1);
        doc.desktop.rail.dashboard = true;
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        let pill_bottom = rect_of(&layout, "workspaces", 0).1 - 6.0 + 164.0;
        let dashboard = rect_of(&layout, "dashboard", 0);
        assert_eq!(dashboard, (18.0, pill_bottom + 12.0, 24.0, 24.0));
        assert_eq!(item(&layout, "dashboard", 0).target, RailTarget::Dashboard);
        let status = blocks_of(&config, &quiet_model(), 1080.0)
            .iter()
            .find_map(|block| match block {
                Block::Status { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("the status pill renders");
        assert_eq!(status, (10.0, dashboard.1 + 24.0 + 12.0, 40.0, 66.0));

        // An empty groups list renders no GROUP content and hits nothing
        // in the middle — but the bottom cluster still renders (L8 S3
        // #5): the settings gear is the way back in every desktop layout.
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.groups.clear();
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        for group_module in ["workspaces", "clock", "tray", "focused_app", "media"] {
            assert!(
                layout.items.iter().all(|item| item.module != group_module),
                "{group_module} must stay off an empty groups list"
            );
        }
        assert!(
            layout.items.iter().any(|item| item.module == "settings"),
            "the gear anchors even a bare rail"
        );
        assert_eq!(layout.hit_at(30.0, 540.0), None);

        // An unknown module id inside a group is skipped, not fatal (the
        // parser rejects it for real configs; layout stays defensive).
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.groups[0].modules.push("ghost".into());
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        assert!(layout.items.iter().all(|item| item.module != "ghost"));
    }

    #[test]
    fn empty_workspace_slots_pad_the_pill_with_faint_dots() {
        // The reference clamps the pill to at least 5 slots: model state
        // renders first, the padding slots are faint placeholder dots.
        let config = config(); // preset: min_workspaces = 5
        let model = ws_model(2);
        let layout = layout_rail(&config, &model, 1080.0);
        let slots: Vec<&RailItem> = layout
            .items
            .iter()
            .filter(|item| item.module == "workspaces")
            .collect();
        assert_eq!(slots.len(), 5, "the pill pads to the configured minimum");
        for (index, slot) in slots.iter().enumerate() {
            assert_eq!(slot.target, RailTarget::Workspace { index });
        }
        // The padded pill keeps the 5-slot geometry.
        assert_eq!(slots[4].rect, (16.0, 56.0 + 4.0 * 31.0, 28.0, 28.0));

        // Paint: padded slots draw the faint token's dot; a real, plain
        // unfocused slot draws the muted dot — never confused.
        let mut pixmap = tiny_skia::Pixmap::new(60, 1080).expect("rail canvas");
        let mut engine = crate::render::TextEngine::new();
        paint_rail(&mut pixmap, &mut engine, &model, &config, 1.0);
        let pixel = |rect: Rect| {
            let c = pixmap.pixel(rect.0 as u32 + 14, rect.1 as u32 + 14).unwrap().demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        };
        let ctx = config.document.eval_context().ok();
        let token = |name: &str| {
            ctx.as_ref().and_then(|c| c.token(name)).and_then(crate::config::Value::as_color)
        };
        let faint = token("faint").map(rgba).expect("the faint token");
        assert_eq!(pixel(slots[2].rect), faint, "padded slot draws faint");
        assert_ne!(pixel(slots[1].rect), faint, "a real plain slot is not faint");

        // The pill never exceeds the reference's 10-slot clamp.
        let model = ws_model(12);
        let layout = layout_rail(&config, &model, 1080.0);
        assert_eq!(
            layout.items.iter().filter(|item| item.module == "workspaces").count(),
            10,
            "slots clamp at the reference's 10"
        );
        // And a model already at/over the minimum never shrinks.
        let config_off = bare_config(); // min_workspaces = 0
        let layout = layout_rail(&config_off, &ws_model(3), 1080.0);
        assert_eq!(
            layout.items.iter().filter(|item| item.module == "workspaces").count(),
            3,
            "no padding when the slot is off"
        );
    }

    #[test]
    fn compact_ladder_keeps_everything_inside_a_720p_screen() {
        let config = config();
        let limit = 720.0 - PAD;

        // Preset worst case: 10 workspaces, 6 tray chips, a long window
        // title. The rotated window title yields before anything else —
        // then the ladder drops one tray chip and re-offers the slots;
        // the power button anchors the bottom.
        let mut worst = tray_model(6);
        worst.workspaces = ws_model(10).workspaces;
        worst.focused_app_title = "una pieza con un título largo que no cabe".repeat(6);
        let layout = layout_rail(&config, &worst, 720.0);
        let bottom = layout.items.iter().map(|i| i.rect.1 + i.rect.3).fold(0.0, f32::max);
        assert!(bottom <= limit, "content stays inside 720p, bottom {bottom}");
        assert_eq!(bottom, limit, "the fitting plan distributes the free space");
        assert_eq!(
            layout.items.iter().filter(|i| i.module == "focused_app").count(),
            1,
            "the active-window column keeps standing"
        );
        let app_title = blocks_of(&config, &worst, 720.0).iter().find_map(|block| match block {
            Block::FocusedApp { title, .. } => title.clone(),
            _ => None,
        });
        assert!(app_title.is_none(), "the window title yields first");
        assert_eq!(item(&layout, "power", 0).target, RailTarget::Session, "power anchors");

        // A lighter squeeze: the gear STAYS (L8 S3 #5 — the only way back
        // to settings never yields), so the title, one tray chip and the
        // status pill absorb it; the anchored power button stays.
        let layout = layout_rail(&config, &worst, 820.0);
        let bottom = layout.items.iter().map(|i| i.rect.1 + i.rect.3).fold(0.0, f32::max);
        assert!(bottom <= 820.0 - PAD, "content stays inside, bottom {bottom}");
        assert_eq!(
            layout.items.iter().filter(|i| i.module == "tray").count(),
            5,
            "one tray chip sheds, as before"
        );
        assert!(
            layout.items.iter().any(|i| i.module == "settings"),
            "the gear survives every squeeze"
        );
        assert!(
            layout.items.iter().all(|i| i.module != "status"),
            "the pill is the slot that yields before the gear"
        );
        assert_eq!(item(&layout, "power", 0).target, RailTarget::Session);

        // The F15 composition (media column, bell, loose chips) keeps
        // compacting the same ladder: after the two titles yield, tray
        // chips drop one by one — one always stays.
        let legacy = legacy_config();
        let mut deep = tray_model(6);
        deep.workspaces = ws_model(10).workspaces;
        deep.media.push(PlayerState {
            identity: "mpd".into(),
            bus_name: "org.mpris.MediaPlayer2.mpd".into(),
            owner: ":1.2".into(),
            status: PlaybackStatus::Playing,
            track: TrackMeta {
                title: "una pieza con un título largo".repeat(6),
                artists: vec![],
                album: String::new(),
                art_url: String::new(),
                length_micros: None,
                track_id: None,
            },
            position_micros: None,
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            can_seek: false,
        });
        let layout = layout_rail(&legacy, &deep, 660.0);
        let bottom = layout.items.iter().map(|i| i.rect.1 + i.rect.3).fold(0.0, f32::max);
        assert!(bottom <= 660.0 - PAD, "content stays inside, bottom {bottom}");
        let tray: Vec<_> = layout.items.iter().filter(|i| i.module == "tray").collect();
        assert!((1..=6).contains(&tray.len()), "tray keeps at least one, got {}", tray.len());
        assert!(tray.iter().all(|chip| matches!(chip.target, RailTarget::Tray { .. })));
        assert!(
            !layout.items.iter().any(|item| item.module == "media"),
            "the media column yields with the window's title gone"
        );
        let media_title = blocks_of(&legacy, &deep, 660.0).iter().find_map(|block| match block {
            Block::Media { title, .. } => title.clone(),
            _ => None,
        });
        assert!(media_title.is_none(), "the media title yields with the window's");

        // Comfortable case: 1080 keeps everything, window title at full
        // length.
        let layout = layout_rail(&config, &tray_model(6), 1080.0);
        assert_eq!(
            layout.items.iter().filter(|i| i.module == "tray").count(),
            6,
            "nothing truncates with room to spare"
        );
        let app_title = blocks_of(&config, &tray_model(6), 1080.0).iter().find_map(|block| match block {
            Block::FocusedApp { title, .. } => title.clone(),
            _ => None,
        });
        let (rect, _) = app_title.expect("the title shows at full height");
        assert_eq!(rect.3, 150.0, "no squeeze at 1080");
    }

    #[test]
    fn paint_draws_title_status_power_dashboard_and_skips_unresolved_logo() {
        // A logo name nothing resolves (deterministic in test envs), a
        // layout chip label, and the dashboard button turned on (the
        // preset leaves it off) — every optional slot paints.
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.logo = "oh-shell-no-such-icon".into();
        doc.desktop.rail.layout_code = "us".into();
        doc.desktop.rail.dashboard = true;
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let model = tray_model(1);
        let mut pixmap = tiny_skia::Pixmap::new(60, 1080).expect("rail canvas");
        let mut engine = crate::render::TextEngine::new();
        let layout = paint_rail(&mut pixmap, &mut engine, &model, &config, 1.0);

        // Status pill: pill-colored surface with the real speaker and
        // mic glyphs inside; muted output redraws the speaker glyph
        // (state follows the model, never invented).
        let status = rect_of(&layout, "status", 0);
        let ctx = config.document.eval_context().ok();
        let token = |name: &str| {
            ctx.as_ref().and_then(|c| c.token(name)).and_then(crate::config::Value::as_color)
        };
        let pill = token("pill").map(rgba).expect("the pill token");
        let surface = count_where(&pixmap, (status.0, status.1, 40.0, 66.0), |p| p == pill);
        assert!(surface > 300, "status pill background, got {surface}");
        let speaker_box = (status.0, status.1 + 12.0, 40.0, 18.0);
        let mic_box = (status.0, status.1 + 36.0, 40.0, 18.0);
        let glyph = count_where(&pixmap, speaker_box, is_dark);
        assert!(glyph > 10, "speaker glyph inside the pill, got {glyph}");
        let mic = count_where(&pixmap, mic_box, is_dark);
        assert!(mic > 10, "mic glyph inside the pill, got {mic}");
        let mut muted = tray_model(1);
        muted.audio.output = device(0.75, true);
        let mut pixmap2 = tiny_skia::Pixmap::new(60, 1080).expect("rail canvas");
        let mut engine2 = crate::render::TextEngine::new();
        paint_rail(&mut pixmap2, &mut engine2, &muted, &config, 1.0);
        let glyph2 = count_where(&pixmap2, speaker_box, is_dark);
        assert_ne!(glyph, glyph2, "muted output redraws the pill speaker");

        // Power button: pill surface with accent ink inside.
        let power = rect_of(&layout, "power", 0);
        let accent = rgba(config.theme.accent);
        let power_accent = count_where(&pixmap, power, |p| p == accent);
        assert!(power_accent > 20, "power glyph in accent, got {power_accent}");

        // Dashboard button: a dark calendar glyph inside its chip.
        let dashboard = rect_of(&layout, "dashboard", 0);
        let calendar = count_where(&pixmap, dashboard, is_dark);
        assert!(calendar > 15, "dashboard glyph, got {calendar}");

        // Layout chip: dark text on the pill surface.
        let chip = rect_of(&layout, "layout", 0);
        let label = count_where(&pixmap, chip, is_dark);
        assert!(label > 8, "layout code drawn, got {label}");

        // F16 T3 + S23: the slot never blanks — with the OS logo
        // resolving (the unthemed fallback) it draws the distro mark,
        // otherwise the built-in glyph fills in (the preset's
        // distributor-logo-symbolic is missing from the user's icon
        // theme; it used to draw nothing).
        let blocks = blocks_of(&config, &model, 1080.0);
        let logo = blocks.iter().find_map(|block| match block {
            Block::Logo(rect) => Some(*rect),
            _ => None,
        });
        let logo = logo.expect("the logo block exists even when unresolved");
        let glyph = count_where(&pixmap, logo, |p| p[3] > 0);
        assert!(glyph > 15, "the built-in glyph fills the slot, got {glyph}");

        // The logo is a button: its hit toggles the launcher (F16 T3).
        let hit = layout
            .hit_at(logo.0 + logo.2 / 2.0, logo.1 + logo.3 / 2.0)
            .expect("the logo answers hits");
        assert_eq!(hit.target, RailTarget::Launcher);
    }

    #[test]
    fn the_logo_falls_back_from_the_configured_name_to_os_release_to_the_glyph() {
        // The candidate chain, pinned pure (S23): the configured name
        // first, then os-release LOGO, then os-release ID; duplicates
        // and empties dropped. A name that fails to resolve simply falls
        // through to the next; the glyph draws when everything misses.
        assert_eq!(
            logo_candidates("distributor-logo", Some("cachyos"), Some("cachyos")),
            vec!["distributor-logo".to_string(), "cachyos".to_string()]
        );
        assert_eq!(
            logo_candidates("", Some("cachyos"), Some("cachyos")),
            vec!["cachyos".to_string()],
            "an empty configured logo skips; LOGO and ID dedup to one"
        );
        assert_eq!(
            logo_candidates("", Some("cachyos"), Some("arch")),
            vec!["cachyos".to_string(), "arch".to_string()],
            "LOGO first, ID second"
        );
        assert_eq!(
            logo_candidates("cachyos", Some("cachyos"), None),
            vec!["cachyos".to_string()],
            "a duplicate os logo drops"
        );
        assert_eq!(
            logo_candidates("", None, None),
            Vec::<String>::new(),
            "no candidates: paint draws the glyph"
        );

        // os-release parsing: quotes stripped, first LOGO/ID wins, missing
        // keys answer nothing. ID_LIKE never counts as ID.
        let text = "NAME=\"CachyOS\"\nID=cachyos\nID_LIKE=arch\nLOGO=\"cachyos\"\nLOGO=other\n";
        assert_eq!(parse_os_release_logo(text), Some("cachyos".to_string()));
        assert_eq!(parse_os_release_id(text), Some("cachyos".to_string()));
        assert_eq!(
            parse_os_release_id("ID_LIKE=arch\n"),
            None,
            "ID_LIKE is not ID"
        );
        assert_eq!(parse_os_release_logo("NAME=x\n"), None);
        assert_eq!(parse_os_release_logo("LOGO=\n"), None);
        assert_eq!(parse_os_release_logo("LOGO=plain"), Some("plain".to_string()));
    }

    #[test]
    fn the_symbolic_logo_tints_and_the_real_logo_keeps_its_colours() {
        // S23: a `-symbolic` icon is a monochrome template — tinted with
        // the accent, alpha preserved; anything else keeps its original
        // colours (the distro logo draws as designed, legible on both
        // papers).
        let accent = [10u8, 20, 30, 255];
        let solid = |r: u8, g: u8, b: u8, a: u8| {
            let mut pixmap = tiny_skia::Pixmap::new(4, 4).expect("pixmap");
            for p in pixmap.pixels_mut() {
                *p = tiny_skia::PremultipliedColorU8::from_rgba(
                    ((r as u16 * a as u16 + 127) / 255) as u8,
                    ((g as u16 * a as u16 + 127) / 255) as u8,
                    ((b as u16 * a as u16 + 127) / 255) as u8,
                    a,
                )
                .expect("opaque enough");
            }
            pixmap
        };

        // The real distro logo keeps its colours, whatever its name.
        let cachyos = solid(200, 30, 40, 255);
        let kept = tint_if_symbolic(cachyos, "cachyos", accent);
        let c = kept.pixel(0, 0).expect("pixel").demultiply();
        assert_eq!((c.red(), c.green(), c.blue(), c.alpha()), (200, 30, 40, 255));

        // A symbolic template tints, and antialiased alpha survives.
        let symbolic = solid(0, 0, 0, 255);
        let tinted = tint_if_symbolic(symbolic, "distributor-logo-symbolic", accent);
        let t = tinted.pixel(0, 0).expect("pixel").demultiply();
        assert_eq!((t.red(), t.green(), t.blue(), t.alpha()), (10, 20, 30, 255));

        let soft = solid(0, 0, 0, 128);
        let tinted_soft = tint_if_symbolic(soft, "distributor-logo-symbolic", accent);
        let s = tinted_soft.pixel(0, 0).expect("pixel").demultiply();
        assert_eq!(s.alpha(), 128, "antialiased alpha preserved");
        assert_eq!((s.red(), s.green(), s.blue()), (10, 20, 30), "the accent ink shows");
    }

    #[test]
    fn the_rotated_title_reads_top_to_bottom_facing_right() {
        // S10 (superseding T6's S7 read): the label must read TOP to
        // BOTTOM — rotated 90° clockwise, exactly the pre-T6 render and
        // the reference image's rail ("Desktop" with the D at the top).
        // The user reads it tilting the head clockwise: the glyphs'
        // tops face the column's right edge, and the line's start sits
        // at the box's top edge.
        let config = config();
        let mut model = full_model();
        // "_" is the direction probe and S10 makes it the LABEL: the
        // rail draws focused_app, so the probe rides the app name (the
        // title stays empty — it must not reach the rail at all).
        model.focused_app = "_".into();
        model.focused_app_title = String::new();
        let layout = layout_rail(&config, &model, 1080.0);
        let app = rect_of(&layout, "focused_app", 0);
        let (pixmap, _) = painted_with(&config, &model, 1080);
        let x0 = app.0 as u32;
        let y0 = (app.1 + 26.0) as u32;
        let mut left_ink = 0;
        let mut right_ink = 0;
        for y in 0..150u32 {
            for x in 0..20u32 {
                if pixel(&pixmap, x0 + x, y0 + y)[3] > 100 {
                    if x < 10 {
                        left_ink += 1;
                    } else {
                        right_ink += 1;
                    }
                }
            }
        }
        assert!(
            left_ink > 0 && right_ink == 0,
            "the underscore (glyph-bottom ink) must land in the column's left half under the clockwise rotation: left {left_ink} vs right {right_ink}"
        );
    }

    #[test]
    fn the_title_blit_maps_the_clockwise_corners() {
        // The rotation primitive itself: source (x, y) lands at
        // (dx + sh - 1 - y, dy + x). The line's reading axis (source x)
        // runs DOWN the column — top to bottom, the S10 direction — and
        // the glyphs' tops (source y = 0) face the column's right edge.
        // Pin all three asymmetric corners so a mirror or a flip can
        // never pass for the real thing.
        let mut src = tiny_skia::Pixmap::new(4, 3).expect("src");
        let mut dst = tiny_skia::Pixmap::new(3, 4).expect("dst");
        let paint = |p: &mut tiny_skia::Pixmap, x: u32, y: u32| {
            p.data_mut()[(y * 4 + x) as usize * 4 + 3] = 255;
        };
        let alpha_at = |p: &tiny_skia::Pixmap, x: u32, y: u32| p.pixel(x, y).map_or(0, |c| c.alpha());
        // src (0,0) -> dst (2, 0): the line's start lands top-RIGHT.
        paint(&mut src, 0, 0);
        blit_rotated_cw(&mut dst, &src, 0, 0);
        assert_eq!(alpha_at(&dst, 2, 0), 255, "src top-left lands at dst top-right");
        // src (3,0) -> dst (2, 3): the line's END lands bottom-right
        // (the reading axis runs top to bottom).
        src.data_mut().fill(0);
        paint(&mut src, 3, 0);
        let mut dst2 = tiny_skia::Pixmap::new(3, 4).expect("dst2");
        blit_rotated_cw(&mut dst2, &src, 0, 0);
        assert_eq!(alpha_at(&dst2, 2, 3), 255, "src top-right lands at dst bottom-right");
        // src (0,2) -> dst (0, 0): a glyph's TOP lands top-left (tops
        // face the column's right edge overall).
        src.data_mut().fill(0);
        paint(&mut src, 0, 2);
        let mut dst3 = tiny_skia::Pixmap::new(3, 4).expect("dst3");
        blit_rotated_cw(&mut dst3, &src, 0, 0);
        assert_eq!(alpha_at(&dst3, 0, 0), 255, "src bottom-left lands at dst top-left");
    }

    #[test]
    fn the_active_window_column_shows_desktop_or_the_app_name() {
        // S3: the preset's focused_app module keeps hide_empty = true
        // for the horizontal bar; the rail ignores it — the column always
        // stands, and with no focused window it shows exactly "Desktop"
        // over the desktop glyph, both in the accent ink.
        let config = config();
        let model = full_model(); // focused_app left empty
        let layout = layout_rail(&config, &model, 1080.0);
        let app = rect_of(&layout, "focused_app", 0);
        let (pixmap, _) = painted_with(&config, &model, 1080);
        let icon_box = (app.0, app.1, 20.0, 18.0);
        let glyph = count_where(&pixmap, icon_box, is_red);
        assert!(glyph > 15, "desktop glyph in accent, got {glyph}");
        let title_box = (app.0, app.1 + 26.0, 20.0, 150.0);
        let title_ink = count_where(&pixmap, title_box, is_red);
        assert!(title_ink > 10, "rotated Desktop title in accent, got {title_ink}");

        // A focused window swaps in its app icon and — S10 — the APP
        // NAME as the label, never the window title (the model's
        // focused_app carries the human name; the title shows only in
        // the hover popout). The pixels follow either way.
        let mut focused = full_model();
        focused.focused_app = "Kitty".into();
        focused.focused_app_title = "Gentle Shell — oh-shell".into();
        let mut icon = tiny_skia::Pixmap::new(9, 9).expect("icon canvas");
        for px in icon.data_mut().chunks_exact_mut(4) {
            px.copy_from_slice(&[200, 60, 60, 255]);
        }
        focused.focused_app_icon = Some(icon);
        let app_block = blocks_of(&config, &focused, 1080.0).iter().find_map(|block| match block {
            Block::FocusedApp { title, .. } => title.clone(),
            _ => None,
        });
        let (_, title_text) = app_block.expect("the focused title renders");
        assert_eq!(
            title_text, "Kitty",
            "the rail labels the app, never the window title (S10)"
        );
        let (pixmap2, layout2) = painted_with(&config, &focused, 1080);
        let app2 = rect_of(&layout2, "focused_app", 0);
        let mut icon_changed = false;
        let mut title_changed = false;
        for py in 0..18u32 {
            for px in 0..20u32 {
                if pixel(&pixmap, app.0 as u32 + px, app.1 as u32 + py)
                    != pixel(&pixmap2, app2.0 as u32 + px, app2.1 as u32 + py)
                {
                    icon_changed = true;
                }
            }
        }
        for py in 0..150u32 {
            for px in 0..20u32 {
                if pixel(&pixmap, app.0 as u32 + px, app.1 as u32 + 26 + py)
                    != pixel(&pixmap2, app2.0 as u32 + px, app2.1 as u32 + 26 + py)
                {
                    title_changed = true;
                }
            }
        }
        assert!(icon_changed, "the app icon replaces the desktop glyph");
        assert!(title_changed, "the title follows the focused window");
    }

    #[test]
    fn the_status_pill_is_one_surface_with_per_icon_targets() {
        // S4: one pill in the reference's surface colour — speaker over
        // mic — not loose chips; T3 opens its popouts from the per-icon
        // targets, which tile the pill's interior.
        let config = config();
        let layout = layout_rail(&config, &full_model(), 1080.0);
        let status = rect_of(&layout, "status", 0);
        assert_eq!(item(&layout, "status", 0).target, RailTarget::Audio { device: Device::Output });
        assert_eq!(item(&layout, "status", 1).target, RailTarget::Audio { device: Device::Mic });
        for dy in [5.0, 20.0, 33.0, 45.0, 60.0] {
            let hit = layout.hit_at(30.0, status.1 + dy).expect("pill interior hits");
            assert_eq!(hit.module, "status", "point {} inside the pill", dy);
        }
    }

    #[test]
    fn the_status_pill_grows_slots_for_live_power_state() {
        // F18 T1 (S2/S3): the battery and power-profile icons ride the
        // pill's slot list only while their state exists — a desktop
        // machine without them keeps the exact two-audio-icon pill, and
        // each live icon gains its own hit target tiling the pill.
        let config = config();
        let quiet = layout_rail(&config, &full_model(), 1080.0);
        let (quiet_pill, quiet_icons) = status_block(&blocks_of(&config, &full_model(), 1080.0))
            .expect("the status pill renders");
        assert_eq!(quiet_pill.3, 66.0, "no power state: the pill stays two icons tall");
        assert_eq!(
            quiet_icons.len(),
            2,
            "no power state: the pill keeps exactly its two audio icons"
        );
        assert_eq!(status_targets(&quiet), vec![
            RailTarget::Audio { device: Device::Output },
            RailTarget::Audio { device: Device::Mic },
        ]);

        let mut model = full_model();
        model.battery = Some(crate::power::BatteryState {
            percentage: 76.4,
            charging: crate::power::ChargeState::Charging,
        });
        model.power_profiles = Some(crate::power::ProfilesState {
            available: vec![
                "power-saver".to_string(),
                "balanced".to_string(),
                "performance".to_string(),
            ],
            active: "balanced".to_string(),
        });
        let layout = layout_rail(&config, &model, 1080.0);
        let blocks = blocks_of(&config, &model, 1080.0);
        let (status_pill, icons) = status_block(&blocks).expect("the status pill renders");
        assert_eq!(
            icons.iter().map(|(slot, _)| *slot).collect::<Vec<_>>(),
            vec![
                StatusSlot::Speaker,
                StatusSlot::Mic,
                StatusSlot::Battery,
                StatusSlot::PowerProfile,
            ],
            "speaker, mic, battery, power profile — in pill order"
        );
        assert_eq!(status_pill.3, 114.0, "four icons: 2 pads + 4 glyphs + 3 gaps");
        // The painted icon boxes sit inside their hit tiles. The block
        // rects are screen-absolute (placed), so the pitch is measured
        // from the pill's own top.
        for (index, (_, rect)) in icons.iter().enumerate() {
            assert_eq!(rect.2, 18.0, "icon {} keeps the shared glyph size", index);
            let expected_y = status_pill.1 + 12.0 + index as f32 * 24.0;
            assert_eq!(rect.1, expected_y, "icon {} stacks at the pill's pitch", index);
            let tile = rect_of(&layout, "status", index);
            assert!(
                rect.1 >= tile.1 && rect.1 + rect.3 <= tile.1 + tile.3,
                "icon {} paints inside its hit tile",
                index
            );
        }
        assert_eq!(status_targets(&layout), vec![
            RailTarget::Audio { device: Device::Output },
            RailTarget::Audio { device: Device::Mic },
            RailTarget::Battery,
            RailTarget::PowerProfile,
        ]);

        // Each source gates alone: battery present, no profile service →
        // three icons; service present, no battery → three icons too.
        let mut model = full_model();
        model.battery = Some(crate::power::BatteryState {
            percentage: 10.0,
            charging: crate::power::ChargeState::Discharging,
        });
        let only_battery = layout_rail(&config, &model, 1080.0);
        assert_eq!(status_targets(&only_battery).len(), 3);
        assert_eq!(status_targets(&only_battery)[2], RailTarget::Battery);
        let mut model = full_model();
        model.power_profiles = Some(crate::power::ProfilesState {
            available: vec!["balanced".to_string()],
            active: "balanced".to_string(),
        });
        let only_profiles = layout_rail(&config, &model, 1080.0);
        assert_eq!(status_targets(&only_profiles).len(), 3);
        assert_eq!(status_targets(&only_profiles)[2], RailTarget::PowerProfile);

        // F18 T2 (S4): the Wi-Fi slot rides its own state (no NM or no
        // adapter → no slot), slots between the mic and the battery,
        // and its hit opens the panel (the target routes via
        // rail_popout_focus in main.rs).
        let mut model = full_model();
        model.battery = Some(crate::power::BatteryState {
            percentage: 10.0,
            charging: crate::power::ChargeState::Discharging,
        });
        model.power_profiles = Some(crate::power::ProfilesState {
            available: vec!["balanced".to_string()],
            active: "balanced".to_string(),
        });
        model.wifi = Some(crate::wifi::WifiState {
            enabled: true,
            networks: vec![crate::wifi::NetworkEntry {
                ssid: "casa".to_string(),
                ssid_bytes: b"casa".to_vec(),
                strength: 80,
                security: crate::wifi::Security::Psk,
                connected: true,
                saved: true,
                ap: "/ap/1".to_string(),
                device: "/dev/3".to_string(),
                saved_path: None,
            }],
        });
        let with_wifi = layout_rail(&config, &model, 1080.0);
        assert_eq!(status_targets(&with_wifi), vec![
            RailTarget::Audio { device: Device::Output },
            RailTarget::Audio { device: Device::Mic },
            RailTarget::Wifi,
            RailTarget::Battery,
            RailTarget::PowerProfile,
        ]);
    }

    #[test]
    fn the_power_glyphs_follow_the_drawn_state() {
        // The battery glyph's fill tracks the percentage and the charge
        // state, and each profile draws its own mark — state changes the
        // pixels, never invented.
        let config = config();
        let painted_with = |battery: Option<crate::power::BatteryState>,
                            profiles: Option<crate::power::ProfilesState>| {
            let mut model = full_model();
            model.battery = battery;
            model.power_profiles = profiles;
            let (pixmap, _layout) = painted_with(&config, &model, 1080);
            let (_, icons) = status_block(&blocks_of(&config, &model, 1080.0))
                .expect("the status pill renders");
            let battery_rect = icons
                .iter()
                .find_map(|(slot, rect)| (*slot == StatusSlot::Battery).then_some(*rect));
            let power_rect = icons
                .iter()
                .find_map(|(slot, rect)| (*slot == StatusSlot::PowerProfile).then_some(*rect));
            (pixmap, battery_rect, power_rect)
        };
        let battery = |percentage: f64, charging: crate::power::ChargeState| {
            Some(crate::power::BatteryState { percentage, charging })
        };
        let profiles = |active: &str| {
            Some(crate::power::ProfilesState {
                available: vec![
                    "power-saver".to_string(),
                    "balanced".to_string(),
                    "performance".to_string(),
                ],
                active: active.to_string(),
            })
        };
        let (low, low_rect, _) = painted_with(battery(10.0, crate::power::ChargeState::Discharging), None);
        let (high, high_rect, _) = painted_with(battery(90.0, crate::power::ChargeState::Discharging), None);
        let (low_x, low_y, low_w, low_h) = low_rect.expect("battery icon paints");
        let (high_x, high_y, high_w, high_h) = high_rect.expect("battery icon paints");
        // Count the glyph's own ink color (the fg token), not raw alpha:
        // the pill surface behind the glyph carries alpha on every
        // pixel, so only the drawn color tracks the fill.
        let ctx = config.document.eval_context().ok();
        let fg = ctx
            .as_ref()
            .and_then(|c| c.token("fg"))
            .and_then(crate::config::Value::as_color)
            .map(rgba)
            .expect("the fg token");
        let ink = |pixmap: &tiny_skia::Pixmap, rect: (f32, f32, f32, f32)| {
            count_where(pixmap, rect, |p| p == fg)
        };
        assert!(
            ink(&low, (low_x, low_y, low_w, low_h)) > 5,
            "the battery glyph paints"
        );
        assert_ne!(
            ink(&low, (low_x, low_y, low_w, low_h)),
            ink(&high, (high_x, high_y, high_w, high_h)),
            "the fill tracks the percentage"
        );

        // Charging paints a different glyph (the bolt overlay).
        let (charging, charging_rect, _) =
            painted_with(battery(76.4, crate::power::ChargeState::Charging), None);
        let (discharging, discharging_rect, _) =
            painted_with(battery(76.4, crate::power::ChargeState::Discharging), None);
        let (cx, cy, cw, ch) = charging_rect.expect("battery icon paints");
        let (dx, dy, dw, dh) = discharging_rect.expect("battery icon paints");
        assert_ne!(
            ink(&charging, (cx, cy, cw, ch)),
            ink(&discharging, (dx, dy, dw, dh)),
            "charging redraws the glyph (the accent bolt replaces fg ink)"
        );

        // Each profile name paints its own mark.
        let mut pixels = Vec::new();
        for name in ["power-saver", "balanced", "performance"] {
            let (pixmap, _, power_rect) = painted_with(None, profiles(name));
            let (px, py, pw, ph) = power_rect.expect("power icon paints");
            // The glyph's fg ink, on a per-glyph basis (each profile
            // spends its ink differently).
            let fg_ink = count_where(&pixmap, (px, py, pw, ph), |p| p == fg);
            pixels.push((fg_ink, count_where(&pixmap, (px, py, pw, ph), |p| p[3] > 0)));
        }
        assert!(
            pixels.iter().all(|(fg_ink, _)| *fg_ink > 5),
            "every profile paints, got {pixels:?}"
        );
        assert!(
            pixels[0] != pixels[1] && pixels[1] != pixels[2],
            "different profiles draw different glyphs, got {pixels:?}"
        );
    }

    #[test]
    fn playing_title_rotates_elides_and_follows_the_track() {
        let config = config();
        let mut model = full_model();
        model.media[0].track.title = "Ink".into();
        let (pixmap, layout) = painted(&model, 1080);
        let media = rect_of(&layout, "media", 0);
        // Title box below the note, 20 wide and 150 tall.
        let title_box = (media.0, media.1 + 24.0, 20.0, 150.0);
        let ink = count_where(&pixmap, title_box, |p| p[3] > 100 && p[0] < 190);
        assert!(ink > 20, "rotated title pixels, got {ink}");
        // The title reads downward from the top of the box: its pixels
        // start within the first 40px (the rotated text's first glyphs).
        let head = count_where(&pixmap, (title_box.0, title_box.1, 20.0, 40.0), |p| p[3] > 100);
        assert!(head > 0, "title starts at the top of the box, got {head}");

        // A different title redraws different pixels.
        let mut other = full_model();
        other.media[0].track.title = "Otra pieza".into();
        let (pixmap2, _) = painted(&other, 1080);
        let (x, y, w, h) = title_box;
        let mut changed = false;
        for py in y as u32..(y + h) as u32 {
            for px in x as u32..(x + w) as u32 {
                if pixel(&pixmap, px, py) != pixel(&pixmap2, px, py) {
                    changed = true;
                }
            }
        }
        assert!(changed, "the title follows the track");

        // Elision: the rotated title fits its box height.
        let mut engine = crate::render::TextEngine::new();
        let spec = sans_spec(&config, super::TITLE_SIZE);
        let long = "una pieza con un título largo".repeat(4);
        let fitted = super::fit_title(&mut engine, &long, spec, 1.0, 150.0);
        assert!(fitted.chars().count() < long.chars().count(), "long titles elide");
        assert!(
            engine.measure(&fitted, spec, 1.0) <= 148.0,
            "elided title fits the box, {}",
            engine.measure(&fitted, spec, 1.0)
        );
        assert_eq!(super::fit_title(&mut engine, "Ink", spec, 1.0, 150.0), "Ink");
    }

    #[test]
    fn state_changes_move_the_items() {
        let config = config();
        // No workspaces: no pill; the logo tops the first rendered group
        // — the active-window column's — so the column starts under it.
        let mut model = quiet_model();
        model.workspaces.clear();
        let layout = layout_rail(&config, &model, 1080.0);
        assert!(!layout.items.iter().any(|item| item.module == "workspaces"));
        assert_eq!(rect_of(&layout, "focused_app", 0).1, PAD + 22.0 + 14.0);
        // A paused player hides the note (the reference's visible gate);
        // the media column left the preset, so this composes it the
        // legacy way.
        let legacy = legacy_config();
        let mut model = quiet_model();
        model.media.push(PlayerState {
            identity: "mpd".into(),
            bus_name: "org.mpris.MediaPlayer2.mpd".into(),
            owner: ":1.2".into(),
            status: PlaybackStatus::Paused,
            track: TrackMeta {
                title: "Ink".into(),
                artists: vec![],
                album: String::new(),
                art_url: String::new(),
                length_micros: None,
                track_id: None,
            },
            position_micros: None,
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            can_seek: false,
        });
        let layout = layout_rail(&legacy, &model, 1080.0);
        assert!(!layout.items.iter().any(|item| item.module == "media"));
    }

    #[test]
    fn clock_text_variants_keep_the_block_standing() {
        let config = config();
        let mut model = quiet_model();
        model.time_text = "9".into();
        model.date_text = String::new();
        let layout = layout_rail(&config, &model, 1080.0);
        let clock = rect_of(&layout, "clock", 0);
        // Malformed time renders on one line instead of stacking. No
        // date by default (the reference's showDate = false).
        assert_eq!(clock.3, 22.0 + 19.0, "icon + one digit line");

        let mut model = quiet_model();
        model.time_text = "23:59".into();
        let layout = layout_rail(&config, &model, 1080.0);
        assert_eq!(rect_of(&layout, "clock", 0).3, 62.0, "calendar icon + stacked digits");

        // The date lines come back with the rail's show_date knob.
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.show_date = true;
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let mut model = quiet_model();
        model.time_text = "23:59".into();
        model.date_text = "vie 1 ene".into();
        let layout = layout_rail(&config, &model, 1080.0);
        assert_eq!(rect_of(&layout, "clock", 0).3, 102.0, "stacked clock + date");
    }

    // -------------------------------------------------------------------
    // Painting: real state draws with the existing text/icon machinery
    // -------------------------------------------------------------------

    fn painted(model: &BarModel, height: u32) -> (tiny_skia::Pixmap, RailLayout) {
        // The F15 composition: these tests pin the module painting
        // itself; the preset's own rail has its dedicated tests.
        painted_with(&legacy_config(), model, height)
    }

    fn painted_with(
        config: &crate::render::BarConfig,
        model: &BarModel,
        height: u32,
    ) -> (tiny_skia::Pixmap, RailLayout) {
        let mut pixmap = tiny_skia::Pixmap::new(60, height).expect("rail canvas");
        let mut engine = crate::render::TextEngine::new();
        let layout = paint_rail(&mut pixmap, &mut engine, model, config, 1.0);
        (pixmap, layout)
    }

    fn pixel(pixmap: &tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 4] {
        pixmap
            .pixel(x, y)
            .map_or([0, 0, 0, 0], |p| {
                let p = p.demultiply();
                [p.red(), p.green(), p.blue(), p.alpha()]
            })
    }

    fn count_where<F: Fn([u8; 4]) -> bool>(pixmap: &tiny_skia::Pixmap, box_: Rect, want: F) -> u32 {
        let (x, y, w, h) = box_;
        let mut count = 0;
        for py in y as u32..(y + h) as u32 {
            for px in x as u32..(x + w) as u32 {
                if want(pixel(pixmap, px, py)) {
                    count += 1;
                }
            }
        }
        count
    }

    fn is_dark(p: [u8; 4]) -> bool {
        p[3] > 100 && p[0] < 120 && p[1] < 110
    }

    fn is_red(p: [u8; 4]) -> bool {
        let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
        p[3] > 100 && r > 100 && r > g + 30 && r > b + 30
    }

    #[test]
    fn paint_draws_focused_disc_urgent_and_plain_dots() {
        let model = full_model();
        let (pixmap, layout) = painted(&model, 1080);
        // Focused slot 0: an accent disc fills its 28px slot.
        let accent = count_where(&pixmap, (16.0, 20.0, 28.0, 28.0), |p| is_red(p));
        assert!(accent > 300, "focused disc fills the slot, got {accent}");
        // Its center dot carries the on-accent ink over the disc.
        let slot0 = rect_of(&layout, "workspaces", 0);
        let center = pixel(&pixmap, slot0.0 as u32 + 14, slot0.1 as u32 + 14);
        assert!(center[0] > 230 && center[1] > 220, "on-accent dot, got {center:?}");
        // Urgent slot 1: a small dot in the theme's urgent ink (the Ink
        // preset maps `urgent` to ACCENT_DEEP #5c3431).
        let slot1 = rect_of(&layout, "workspaces", 1);
        let center = pixel(&pixmap, slot1.0 as u32 + 14, slot1.1 as u32 + 14);
        assert_eq!(center, rgba(config().theme.urgent), "urgent dot, got {center:?}");
        // Plain occupied slot 2: a muted dot (no disc).
        let slot2 = rect_of(&layout, "workspaces", 2);
        let center = pixel(&pixmap, slot2.0 as u32 + 14, slot2.1 as u32 + 14);
        assert_eq!(center, [0x76, 0x62, 0x5f, 255], "muted dot, got {center:?}");
        let around = count_where(&pixmap, (slot2.0, slot2.1, 28.0, 28.0), |p| is_red(p));
        assert_eq!(around, 0, "no disc on an unfocused slot");
    }

    #[test]
    fn paint_draws_the_stacked_clock_from_actual_time() {
        let model = full_model();
        let (pixmap, layout) = painted(&model, 1080);
        let clock = rect_of(&layout, "clock", 0);
        // The icon glyph sits in the block's top 22px (dark maroon ink).
        let icon = count_where(&pixmap, (clock.0, clock.1, 40.0, 22.0), is_dark);
        assert!(icon > 20, "clock icon glyph, got {icon}");
        // HH line: ink digits from the model's 10:30.
        let hh = count_where(&pixmap, (clock.0, clock.1 + 22.0, 40.0, 19.0), is_dark);
        assert!(hh > 30, "HH digits, got {hh}");
        // MM line: muted digits (dimmer than ink but present).
        let mm_box = (clock.0, clock.1 + 43.0, 40.0, 19.0);
        let mm = count_where(&pixmap, mm_box, |p| p[3] > 100 && p[0] < 190);
        assert!(mm > 30, "MM digits, got {mm}");
        // Date: day over month, both muted ink.
        let date = count_where(&pixmap, (clock.0, clock.1 + 64.0, 40.0, 38.0), |p| {
            p[3] > 100 && p[0] < 190
        });
        assert!(date > 30, "date lines, got {date}");

        // Differential: a different minute redraws different digits.
        let mut later = full_model();
        later.time_text = "10:31".into();
        let (pixmap2, _) = painted(&later, 1080);
        let (x, y, w, h) = mm_box;
        let mut changed = false;
        for py in y as u32..(y + h) as u32 {
            for px in x as u32..(x + w) as u32 {
                if pixel(&pixmap, px, py) != pixel(&pixmap2, px, py) {
                    changed = true;
                }
            }
        }
        assert!(changed, "MM must follow the model's minute");
    }

    #[test]
    fn paint_draws_bell_badge_speaker_mic_and_tray() {
        let model = full_model();
        let (pixmap, layout) = painted(&model, 1080);
        // Bell glyph (dark ink) + badge circle top-right in the theme's
        // urgent ink (ACCENT_DEEP in the Ink preset).
        let bell = rect_of(&layout, "notifications", 0);
        let glyph = count_where(&pixmap, (bell.0, bell.1, 24.0, 24.0), is_dark);
        assert!(glyph > 15, "bell glyph, got {glyph}");
        let badge = count_where(&pixmap, (bell.0 + 12.0, bell.1, 12.0, 12.0), |p| {
            p == rgba(config().theme.urgent)
        });
        assert!(badge > 20, "unseen badge, got {badge}");

        // Speaker: available at 75% draws waves; muted mic draws a slash.
        let speaker = rect_of(&layout, "audio", 0);
        let waves = count_where(&pixmap, (speaker.0, speaker.1, 24.0, 24.0), is_dark);
        assert!(waves > 15, "speaker glyph, got {waves}");
        let mut muted_mic = full_model();
        muted_mic.audio.output = device(0.75, true);
        let (pixmap2, _) = painted(&muted_mic, 1080);
        let mut diff = 0;
        for py in speaker.1 as u32..(speaker.1 + 24.0) as u32 {
            for px in speaker.0 as u32..(speaker.0 + 24.0) as u32 {
                if pixel(&pixmap, px, py) != pixel(&pixmap2, px, py) {
                    diff += 1;
                }
            }
        }
        assert!(diff > 10, "muted output redraws the glyph, {diff} px changed");

        // Tray: the pixmap chip's red lands inside its 24px slot.
        let tray = rect_of(&layout, "tray", 0);
        let red = count_where(&pixmap, tray, |p| is_red(p));
        assert!(red > 15, "tray pixmap drawn, got {red}");
    }

    #[test]
    fn paint_hides_optional_state_and_badge() {
        let model = quiet_model();
        let (pixmap, layout) = painted(&model, 1080);
        assert!(!layout.items.iter().any(|item| item.module == "media"));
        assert!(!layout.items.iter().any(|item| item.module == "tray"));
        let bell = rect_of(&layout, "notifications", 0);
        let badge = count_where(&pixmap, (bell.0 + 12.0, bell.1, 12.0, 12.0), is_red);
        assert_eq!(badge, 0, "no badge while nothing is unseen");
    }

    #[test]
    fn paint_fits_the_t2_left_strip_buffer() {
        // T4 integration shape: the rail paints over the left strip's
        // paper (idle buffer is rail + screen_radius + 1 = 73 wide at
        // the preset), content centered on the 60px rail, no panic.
        let model = quiet_model();
        let config = config();
        let mut pixmap = tiny_skia::Pixmap::new(73, 1080).expect("strip canvas");
        let mut engine = crate::render::TextEngine::new();
        let layout = paint_rail(&mut pixmap, &mut engine, &model, &config, 1.0);
        assert_eq!(layout.width, 60.0);
        assert_eq!(rect_of(&layout, "workspaces", 0).0, 16.0);
        // The extra 13px strip margin stays untouched (transparent).
        assert_eq!(pixel(&pixmap, 70, 500), [0, 0, 0, 0]);
    }

    // -------------------------------------------------------------------
    // Hits: every item answers hit_at with its target
    // -------------------------------------------------------------------

    #[test]
    fn hit_test_covers_each_item_and_misses_outside() {
        let layout = layout_rail(&config(), &full_model(), 1080.0);
        for expected in layout.items.clone() {
            let (x, y, w, h) = expected.rect;
            let hit = layout.hit_at(x + w / 2.0, y + h / 2.0).expect("center hits");
            assert_eq!(hit.target, expected.target, "target at {:?}", expected.rect);
            assert_eq!(hit.module, expected.module);
        }
        // Dead zones: pads, the rails' left pixel column, past the end.
        assert_eq!(layout.hit_at(30.0, 5.0), None, "top pad is a dead zone");
        assert_eq!(layout.hit_at(30.0, 1078.0), None, "bottom pad is a dead zone");
        assert_eq!(layout.hit_at(-1.0, 500.0), None, "outside the rail");
        // Gaps between groups hit nothing.
        let clock_y = rect_of(&layout, "clock", 0).1;
        assert_eq!(layout.hit_at(30.0, clock_y - 1.0), None, "inter-group gap");
    }

    #[test]
    fn workspace_hits_map_indexes_in_model_order() {
        let layout = layout_rail(&config(), &full_model(), 1080.0);
        for (index, chip) in layout.items.iter().enumerate() {
            let RailTarget::Workspace { index: target } = chip.target else {
                continue;
            };
            assert_eq!(target, index, "slot order matches the model");
            let (x, y, ..) = chip.rect;
            assert!(layout.hit_at(x + 1.0, y + 1.0).is_some(), "corner inside");
            assert_eq!(layout.hit_at(x - 0.5, y + 14.0), None, "just outside misses");
        }
    }

    // -- The settings gear (F17 T2) ------------------------------------------

    #[test]
    fn the_preset_rail_carries_a_settings_gear_targeting_the_panel() {
        let config = config();
        assert!(config.document.desktop.rail.settings, "the preset keeps the gear on");
        let layout = layout_rail(&config, &full_model(), 1080.0);
        let gear = item(&layout, "settings", 0);
        assert_eq!(gear.target, RailTarget::Settings);
        // Hit-testable where it is drawn.
        let (x, y, _w, h) = gear.rect;
        assert_eq!(
            layout.hit_at(x + 1.0, y + 1.0).map(|hit| hit.target.clone()),
            Some(RailTarget::Settings)
        );
        let bottom = rect_of(&layout, "power", 0);
        assert!(y + h <= bottom.1, "the gear sits above the power button");
    }

    #[test]
    fn a_rail_without_the_knob_renders_no_gear() {
        let mut doc = profile::document().expect("the Ink preset parses");
        doc.desktop.rail.settings = false;
        let config = bare_config_of(doc);
        let layout = layout_rail(&config, &full_model(), 1080.0);
        assert!(
            layout.items.iter().all(|item| item.module != "settings"),
            "no gear item when the knob is off"
        );
    }

    #[test]
    fn a_bare_desktop_rail_still_carries_the_gear() {
        // Verifier S3 #5 (L8): `[desktop] enabled = true` with NO rail
        // groups planned an empty rail — the bottom cluster (gear
        // included) only joined "the last rendered group", and there was
        // none. The way back to settings must exist in EVERY desktop
        // layout: the cluster renders even with zero groups.
        let mut doc = profile::document().expect("the Ink preset parses");
        doc.desktop.rail.groups.clear();
        doc.desktop.rail.logo.clear();
        doc.desktop.rail.dashboard = false;
        doc.desktop.rail.layout_code.clear();
        doc.desktop.rail.status = false;
        doc.desktop.rail.power = false;
        doc.desktop.rail.min_workspaces = 0;
        // settings keeps its default (on): the gear is the one way back.
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        assert_eq!(
            layout.items.iter().filter(|item| item.module == "settings").count(),
            1,
            "exactly the settings gear renders on a bare rail"
        );
        assert_eq!(item(&layout, "settings", 0).target, RailTarget::Settings);
        let (x, y, _w, _h) = item(&layout, "settings", 0).rect;
        assert_eq!(
            layout.hit_at(x + 1.0, y + 1.0).map(|hit| hit.target.clone()),
            Some(RailTarget::Settings),
            "the gear is hittable on the bare rail"
        );
    }

    #[test]
    fn the_gear_survives_the_compact_ladder_while_the_pill_yields() {
        // Verifier S3 #5 (L8): the compact ladder treated the gear as an
        // optional slot, so a tight screen removed the ONLY way back to
        // settings — the style switch would have become one-way. The
        // gear joins the power button as an anchor: squeezed past
        // fitting, the status pill yields, the gear stays.
        let mut doc = profile::document().expect("the Ink preset parses");
        doc.desktop.rail.groups = vec![crate::desktop::RailGroup {
            name: "workspaces".into(),
            modules: vec!["workspaces".into()],
        }];
        doc.desktop.rail.logo.clear();
        doc.desktop.rail.dashboard = false;
        doc.desktop.rail.layout_code.clear();
        doc.desktop.rail.power = true;
        doc.desktop.rail.status = true;
        doc.desktop.rail.settings = true;
        doc.desktop.rail.min_workspaces = 0;
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let model = quiet_model();

        // Full-fit content height (everything renders, nothing yields).
        let tall = layout_rail(&config, &model, 4000.0);
        let bottom = tall.items.iter().map(|i| i.rect.1 + i.rect.3).fold(0.0, f32::max);
        // One slot over the no-status fit: the ladder sheds the pill
        // (the optional slot) and MUST keep the gear.
        let layout = layout_rail(&config, &model, bottom - 24.0);
        assert!(
            layout.items.iter().any(|item| item.module == "settings"),
            "the gear anchors: it may never yield"
        );
        assert!(
            layout.items.iter().all(|item| item.module != "status"),
            "the status pill is the slot that yields"
        );
        assert_eq!(item(&layout, "power", 0).target, RailTarget::Session, "power anchors");
    }
}

