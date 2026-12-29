//! F15 T6: the tabbed dashboard that grows down from the top edge — the
//! pinned caelestia-ink `dashboard.rs` @ 5bed682 restated on the shell's
//! rendering machinery, the same move [`crate::render::rail`] made for the
//! reference bar.
//!
//! The reference drawer is one clip box with a tab page inside it
//! (Dashboard, Media or Performance); the box stays put while the page
//! hangs from the screen edge, so a tab change keeps the header still and
//! an open animation just reveals the page row by row. This module owns
//! that page: [`layout_dashboard`] is pure page-local geometry for hit
//! testing, [`paint_dashboard`] draws a tab's page into any pixmap at any
//! scale through a clip [`Mask`] of the shown drawer hole, and
//! [`dashboard_hole`] reads the hole out of the T5 planned spans.
//!
//! Everything visible comes from real shell state or degrades the way the
//! reference itself degrades. Reactive today: the header tabs, the stacked
//! clock and month calendar ([`BarModel::time_text`], [`BarModel::today`]
//! through `calendar_grid`, Monday-first like the reference), the media
//! card and page (the exact player `panel_player` displays — title,
//! album, artists, cover art, progress ring and slider from
//! `position_micros` / `length_micros`, the player chip, "now playing"/
//! "quiet") and the transport. The user card shows the real distro,
//! compositor and uptime when the machine answers and a no-data dash
//! per row when it does not. Nothing is invented.
//!
//! F17 T6 S8 brought the performance
//! tab back on real machine samples ([`crate::stats::SystemStats`] —
//! CPU load and temperature, memory, root-filesystem usage and amdgpu
//! load and temperature where the hardware exposes them), and F17 T8
//! (S13) restyled it to the user's reference image: three circular
//! dials in a row (the CPU dial the larger primary ×1.2), each a bottom
//! arc (temperature / memory fraction, accent over the track) and a top
//! arc (usage, ink over the pale track) with the reference's rounded-
//! cap end dots and the 10° gap between them, the big figure + caption
//! centered, the secondary figure + caption at the dial's right edge,
//! and a header that stacks each tab's icon above its label. The dial
//! geometry, arc sectors (45°..220° / 230°..360°), 90°C temp scale and
//! figure formats (ceil °C, trimmed-decimal GiB, floored storage) port
//! the upstream caelestia dial row at ×0.9 to the shell's 800px page.
//!
//! F17 T12 (S16-S17) rebuilt the Dashboard tab to the user's reference
//! image (ref/4.png, only that tab): the weather card is back —
//! Open-Meteo through [`crate::weather`] (city from the config or the
//! system timezone, never IP geolocation; the fetch is worker-side,
//! TTL-gated and bounded; an offline machine sees the honest
//! placeholder) — with the user card beside it (real distro,
//! compositor and uptime through [`crate::sysinfo`], plus the `~/.face`
//! avatar), the stacked clock, the month calendar (adjacent-month days
//! dimmed, today on its accent disc), the CPU/memory/storage vertical
//! bars (the sampler's own data, one bar per resource with its icon),
//! and the media card extended with the bongo cat: the upstream
//! caelestia asset embedded verbatim ([`crate::gif::BONGO_ASSET`],
//! GPL-3, see `assets/bongocat.LICENSE`), decoded lazily, animated at
//! its native 10 fps only while this tab is visible AND media is
//! playing, disable-able through the settings toggle and freed with the
//! drawer. When the toggle is off (or the asset undecodable) the card
//! keeps its cinnabar name seal. The other two tabs are untouched.
//!
//! Deliberate divergences, all documented:
//!
//! - The drawer hole keeps the pinned Dashboard tab's 800×446 box
//!   (`drawer::DASHBOARD_SIZE`); the reference reshapes it per tab
//!   (Media 800×392, Performance 800×360). Per-tab boxes need a
//!   `DrawerSizes` change (`src/desktop/drawer.rs`); the T6 wiring
//!   shipped with the pinned box and the divergence stands — the
//!   shorter pages hang from the screen edge inside the taller box,
//!   paper below them, while the page-local layout already sizes each
//!   tab ([`DashTab::size`]).
//! - Artwork: [`BarModel::media_art`] carries the decoded cover the
//!   artwork loader produced for the displayed player's source; while
//!   nothing has loaded the art circles draw the reference's own
//!   folder-music fallback.
//! - Icons are hand-drawn glyphs (rail convention) instead of theme
//!   lookups: deterministic pixels in every test environment.
//! - The reference's `medium` weight and tabular-number font features
//!   have no [`TextSpec`] slot; text uses the configured sans at the
//!   pinned sizes. The name seal draws unrotated (its −4° is cosmetic).
//! - The media tab's spectrum ring has no spectrum backend; it draws a
//!   static track ring at the spectrum's base radius. Hover fills and
//!   keyboard tab-cycling are not routed: the wiring landed with
//!   presses only, and the drawer hovers as a whole.
//! - The seek slider commits on release: [`seek_command`] builds the
//!   MPRIS `SetPosition` from the drawn player's track id and length,
//!   and the shell sends it when the drag ends (click and drag both).
//!
//! The press contract completes the rail's pause-only rule: a rail press
//! only ever pauses (`main::rail_media_command`), and the dashboard's
//! media tab is where resume lands — [`transport_press`] plays a paused
//! player (CanPlay) and pauses a playing one (CanPause), binding to the
//! exact player the drawn card rendered (the audio panel's never-retarget
//! rule; the backend still rejects a dead owner).
//!
//! No Wayland input code here: [`DashLayout::hit_at`] and
//! [`transport_press`] are the click API the desktop's pointer router
//! consumes.

use crate::desktop::drawer::{self, DrawerSpans};
use crate::media::PlaybackStatus;
use crate::media_panel;
use crate::theme::Rgba;
use tiny_skia::PathBuilder;

use super::{
    dimmed, draw_next_glyph, draw_note_placeholder, draw_pause_glyph,
    draw_play_glyph, draw_previous_glyph, rgba, rounded_rect, BarConfig, BarModel, Rect,
    TextEngine, TextSpec,
};

// --- pinned measurements (pinned `dashboard.rs` @ 5bed682) --------------

/// The page's `padding(0, PAD)` — horizontal only; the header hangs from
/// the screen edge.
pub const PAD: f32 = 16.0;
/// The header band the tabs live in.
pub const HEADER: f32 = 56.0;
/// The body starts here; the reference then leaves 14 px below the body.
pub const BODY_TOP: f32 = 13.0 + 55.0;
/// A tab button's height in the header.
pub const TAB_H: f32 = 40.0;
/// `CARD_STYLE.radius(18)` — every card.
pub const CARD_RADIUS: f32 = 18.0;
/// The cards' row gap (`gap(13)`).
const BODY_GAP: f32 = 13.0;

// Dashboard tab cards: (width, height) pairs, pinned to ref/4.png's
// proportions (F17 T12). Row one: weather + user across the left
// column (224 + 13 + 331 = 568 = DASH_BODY_W). Row two: clock +
// calendar + resources (96 + 13 + 350 + 13 + 96 = 568). The media
// card runs down the right for both rows; 104 + 13 + 247 = 364 closes
// the page exactly as before.
const WEATHER_SIZE: (f32, f32) = (224.0, 104.0);
const USER_SIZE: (f32, f32) = (331.0, 104.0);
const CLOCK_SIZE_CARD: (f32, f32) = (96.0, 247.0);
const CALENDAR_SIZE: (f32, f32) = (350.0, 247.0);
const RESOURCES_SIZE: (f32, f32) = (96.0, 247.0);
const MEDIA_CARD_SIZE: (f32, f32) = (187.0, 364.0);
/// The dashboard tab's left column (`dash_body`).
const DASH_BODY_W: f32 = 568.0;

// Media page (the reference `media_page`, width 768 height 310).
const RING_STACK: (f32, f32) = (250.0, 250.0);
const CONTROLS_W: f32 = 236.0;
const BIG_BUTTON: f32 = 46.0;
const SMALL_BUTTON: f32 = 32.0;
const SLIDER_W: f32 = 210.0;

// Performance page (the reference image's dial row, scaled ×0.9 to the
// shell's 800px page: upstream sizes the dials 200/240/200 with a 10px
// stroke on an ~860px panel).
/// The dial's outer square (GPU/Memory); the CPU dial draws ×1.2.
const DIAL_SIZE: f32 = 180.0;
/// The CPU dial's primary scale (upstream `primaryMult`).
const DIAL_PRIMARY_MULT: f32 = 1.2;
/// The arc stroke (upstream thickness 10 × 0.9; the CPU dial × 1.2).
const DIAL_STROKE: f32 = 9.0;
/// The bottom-left arc (temperature / memory fraction): 45°..220°,
/// canvas degrees (y down, clockwise from +x).
const ARC1_START: f32 = 45.0;
const ARC1_END: f32 = 220.0;
/// The top-right arc (usage): 230°..360°.
const ARC2_START: f32 = 230.0;
const ARC2_END: f32 = 360.0;
/// 90°C tops the temperature arc (upstream `Math.min(1, temp/90)`).
const TEMP_ARC_MAX_C: f32 = 90.0;
/// The dial row's fonts (upstream pt sizes × 0.9: big 28, caption 12,
/// side 11; the CPU dial multiplies by 1.2).
const DIAL_BIG: f32 = 25.2;
const DIAL_CAPTION: f32 = 10.8;
const DIAL_SIDE: f32 = 9.9;
/// The dial row's body: the page below the header (68..360).
const PERF_BODY: (f32, f32) = (768.0, 292.0);

/// The three dial origins (GPU, CPU, Memory): upstream's Row — 27px
/// left pad, 40.5px right pad, two even gaps — with every dial centered
/// on the body row's mid so the 180/216/180 squares read as one row.
fn dial_layouts() -> [(f32, f32, f32); 3] {
    let d0 = DIAL_SIZE;
    let d1 = DIAL_SIZE * DIAL_PRIMARY_MULT;
    let d2 = DIAL_SIZE;
    let left = PAD + 27.0;
    let right = 40.5;
    let gap = (PERF_BODY.0 - 27.0 - right - d0 - d1 - d2) / 2.0;
    let mid = BODY_TOP + PERF_BODY.1 / 2.0;
    [
        (left, mid - d0 / 2.0, d0),
        (left + d0 + gap, mid - d1 / 2.0, d1),
        (left + d0 + gap + d1 + gap, mid - d2 / 2.0, d2),
    ]
}

/// The reference's big temperature figure: `Math.ceil` + "°C".
fn fmt_temp(celsius: f32) -> String {
    format!("{}°C", celsius.ceil() as i64)
}

/// The reference's memory figure: one decimal with trailing zeros
/// trimmed (`+value.toFixed(1)`), GiB — MiB below one.
fn fmt_mem(gib: f32) -> String {
    if gib >= 1.0 {
        let text = format!("{gib:.1}");
        let trimmed = text
            .strip_suffix('0')
            .and_then(|rest| rest.strip_suffix('.'))
            .unwrap_or(&text);
        format!("{trimmed}GiB")
    } else {
        format!("{}MiB", (gib * 1024.0).round() as i64)
    }
}

/// The reference's storage figure: `Math.floor` + unit (MiB below one).
fn fmt_storage(gib: f32) -> String {
    if gib >= 1.0 {
        format!("{}GiB", gib.floor() as i64)
    } else {
        format!("{}MiB", (gib * 1024.0).round() as i64)
    }
}

/// The reference's no-data figure: an em dash when the machine does not
/// expose the value, the formatted figure when it does.
fn dash_or<T>(value: Option<T>, format: &impl Fn(T) -> String) -> String {
    value.map_or_else(|| "\u{2014}".to_string(), |v| format(v))
}

/// The seek slider's drag band: the groove plus this margin on every
/// side, so the 4px track is grabbable without pixel hunting.
pub const SLIDER_GRAB: f32 = 8.0;

/// A progress ring's radius (the dashboard-tab card: 132/2 − 3).
const CARD_RING_R: f32 = 63.0;

/// Upstream text metrics: the line box is `size * 1.2` rounded, at least
/// a pixel (the rail's `metrics()` convention).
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

/// The dashboard's palette slots: Ink tokens with theme fallbacks, so a
/// config without the extra tokens still paints legibly (the rail's
/// `RailPalette` convention, widened to the page's full set).
#[derive(Clone, Copy)]
struct DashPalette {
    /// Token `bg` slot: the paper the cards sit on.
    surface: Rgba,
    /// Token `card` (reference CARD): card surfaces.
    card: Rgba,
    /// Token `divider` (reference DIVIDER): the header rule.
    divider: Rgba,
    /// Token `fg` (reference INK).
    ink: Rgba,
    /// Token `muted` (reference MUTED).
    muted: Rgba,
    /// Token `faint` (reference FAINT).
    faint: Rgba,
    /// Token `accent` (reference ACCENT): the cinnabar.
    accent: Rgba,
    /// Token `accent_deep` (reference ACCENT_DEEP): clock digits.
    accent_deep: Rgba,
    /// Token `on_accent` (reference ON_ACCENT): ink over cinnabar.
    on_accent: Rgba,
    /// Token `track` (reference TRACK): ring/slider/gauge grooves.
    track: Rgba,
    /// Token `umber` (reference UMBER): the memory dial's side icon.
    umber: Rgba,
    /// Token `olive` (reference OLIVE): the uptime icon.
    olive: Rgba,
}

impl DashPalette {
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
            surface: theme.bg,
            card: or("card", theme.card),
            divider: or("divider", theme.muted),
            ink: or("fg", theme.fg),
            muted: theme.muted,
            faint: or("faint", theme.muted),
            accent: theme.accent,
            accent_deep: or("accent_deep", theme.accent),
            on_accent: or("on_accent", theme.on_accent),
            track: or("track", theme.hover),
            umber: or("umber", theme.muted),
            olive: or("olive", theme.muted),
        }
    }
}

// --- model --------------------------------------------------------------

/// The dashboard's three tabs (reference `Tab` order; the weather page
/// stays unrestored — the shell has no backend for it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DashTab {
    Dashboard,
    Media,
    Performance,
}

impl DashTab {
    /// Reference `Tab::ALL` order.
    pub const ALL: [DashTab; 3] = [DashTab::Dashboard, DashTab::Media, DashTab::Performance];

    /// The header label (reference `Tab::name`).
    pub fn name(self) -> &'static str {
        match self {
            DashTab::Dashboard => "Dashboard",
            DashTab::Media => "Media",
            DashTab::Performance => "Performance",
        }
    }

    /// The reference page box, border band included (`Tab::size`). The
    /// shell's drawer hole stays the Dashboard tab's box for now (see the
    /// module docs); the shorter pages still draw at these heights.
    pub fn size(self) -> (f32, f32) {
        match self {
            DashTab::Dashboard => (800.0, 446.0),
            DashTab::Media => (800.0, 392.0),
            DashTab::Performance => (800.0, 360.0),
        }
    }
}

/// One transport button of the dashboard's media card (the audio panel's
/// button set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DashButton {
    Previous,
    PlayPause,
    Next,
}

/// What a click on the dashboard page means. Player payloads carry the
/// exact identity + owner the drawn card rendered — commands travel
/// verbatim, never retargeted.
#[derive(Clone, Debug, PartialEq)]
pub enum DashTarget {
    /// Switch the drawer to this tab.
    Tab(DashTab),
    Previous { identity: String, owner: String },
    PlayPause { identity: String, owner: String },
    Next { identity: String, owner: String },
}

/// One hit-testable dashboard region, page-local logical px in
/// [`layout_dashboard`] and pixmap-local in [`paint_dashboard`]'s result.
#[derive(Clone, Debug, PartialEq)]
pub struct DashItem {
    pub rect: Rect,
    pub target: DashTarget,
}

/// One display-only region, named for tests; the router hovers the
/// drawer as a whole, never one card.
#[derive(Clone, Debug, PartialEq)]
pub struct DashCard {
    pub name: &'static str,
    pub rect: Rect,
}

/// The media tab's slider: groove rect plus the exact player it displays.
/// The value comes from [`DashLayout::slider_value_at`]; the release
/// commits it through [`seek_command`].
#[derive(Clone, Debug, PartialEq)]
pub struct DashSlider {
    pub groove: Rect,
    pub identity: String,
    pub owner: String,
}

/// The dashboard's layout for one frame. [`layout_dashboard`] returns it
/// page-local; [`paint_dashboard`] returns the same layout translated
/// into pixmap-local coordinates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DashLayout {
    /// The shown drawer hole: `(from, top, width, height)` in the same
    /// coordinate space as the items.
    pub hole: Rect,
    pub items: Vec<DashItem>,
    pub cards: Vec<DashCard>,
    pub slider: Option<DashSlider>,
}

impl DashLayout {
    /// The item whose region contains the point, if any.
    pub fn hit_at(&self, x: f32, y: f32) -> Option<&DashItem> {
        self.items.iter().find(|item| super::rect_contains(item.rect, x, y))
    }

    /// The slider value (0..=1) for a pointer x, when the layout has one.
    pub fn slider_value_at(&self, x: f32) -> Option<f32> {
        let slider = self.slider.as_ref()?;
        let (gx, gw) = (slider.groove.0, slider.groove.2);
        Some(((x - gx) / gw.max(1.0)).clamp(0.0, 1.0))
    }
}

/// The shown drawer hole a page paints into: `from..to` along the top
/// edge, `depth` down — pixmap-local logical px, y always starting at the
/// pixmap's top row (the top strip's buffer origin is the screen's top).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DashHole {
    pub from: f32,
    pub to: f32,
    pub depth: f32,
}

impl DashHole {
    /// The full pinned Dashboard box: pixel proofs paint page-local with
    /// this.
    pub fn full(width: f32, depth: f32) -> Self {
        Self { from: 0.0, to: width, depth }
    }
}

/// Reads the shown dashboard hole out of the T5 planned spans: the top
/// span's box, or `None` while it is closed (an inert span never paints).
pub fn dashboard_hole(spans: &DrawerSpans) -> Option<DashHole> {
    let top = spans.top;
    (top != crate::desktop::frame::Span::CLOSED && top.to > top.from && top.depth > 0.0)
        .then_some(DashHole { from: top.from, to: top.to, depth: top.depth })
}

/// The player a dashboard media view displays: the audio panel's own
/// determinism (playing first, then paused, ties by bus identity), so the
/// drawer and the bar can never disagree about the shown player.
fn displayed_player<'a>(model: &'a BarModel) -> Option<&'a crate::media::PlayerState> {
    media_panel::panel_player(&model.media)
}

/// Progress 0..=1 from the displayed player's position and declared
/// length. A missing or zero length is progress 0 (the reference's rule).
fn progress_of(model: &BarModel) -> f32 {
    displayed_player(model)
        .and_then(|player| match (player.position_micros, player.track.length_micros) {
            (Some(position), Some(length)) if length > 0 => {
                Some((position as f32 / length as f32).clamp(0.0, 1.0))
            }
            _ => None,
        })
        .unwrap_or(0.0)
}

/// `m:ss`, the reference's `fmt_time`. A missing length renders `--:--`.
fn fmt_time(micros: Option<u64>) -> String {
    match micros {
        Some(micros) => {
            let seconds = micros / 1_000_000;
            format!("{}:{:02}", seconds / 60, seconds % 60)
        }
        None => "--:--".to_string(),
    }
}

/// The transport command one media-button press means for the EXACT
/// player the card rendered. This is where the rail's pause-only contract
/// completes: a playing player pauses (CanPause), a PAUSED PLAYER RESUMES
/// (CanPlay) — the rail never resumes, the dashboard does. Missing
/// capability = inert press (`None`, the dimmed glyph). Identity and
/// owner travel verbatim; the backend's owner check still rejects a dead
/// player.
pub fn transport_press(
    player: &crate::media::PlayerState,
    button: DashButton,
) -> Option<crate::media::MediaCommand> {
    // The audio panel's own capability rules, applied to the exact player
    // the card rendered: playing pauses (CanPause), PAUSED RESUMES
    // (CanPlay) — the dashboard side of the rail's pause-only contract.
    let (identity, owner) = (&player.identity, &player.owner);
    let bound = |command| {
        Some(command)
    };
    match button {
        DashButton::Previous if player.can_go_previous => {
            bound(crate::media::MediaCommand::Previous {
                identity: identity.clone(),
                owner: owner.clone(),
            })
        }
        DashButton::Next if player.can_go_next => {
            bound(crate::media::MediaCommand::Next {
                identity: identity.clone(),
                owner: owner.clone(),
            })
        }
        DashButton::PlayPause => {
            media_panel::play_pause_action(player.status, player.can_play, player.can_pause)
                .map(|kind| match kind {
                    crate::media::MediaCommandKind::Play => {
                        crate::media::MediaCommand::Play {
                            identity: identity.clone(),
                            owner: owner.clone(),
                        }
                    }
                    crate::media::MediaCommandKind::Pause => {
                        crate::media::MediaCommand::Pause {
                            identity: identity.clone(),
                            owner: owner.clone(),
                        }
                    }
                    _ => unreachable!("play_pause_action only maps Play and Pause"),
                })
        }
        _ => None,
    }
}

/// The seek command one slider release means for the EXACT drawn player:
/// MPRIS `SetPosition` at `fraction` of the declared length, only when the
/// player advertises `CanSeek` and names its track id. Identity and owner
/// travel verbatim (the never-retarget rule); a missing capability, length
/// or track id is an inert press.
pub fn seek_command(
    player: &crate::media::PlayerState,
    fraction: f32,
) -> Option<crate::media::MediaCommand> {
    if !player.can_seek {
        return None;
    }
    let length = player.track.length_micros.filter(|length| *length > 0)?;
    let track_id = player.track.track_id.clone()?;
    let target = (f64::from(fraction.clamp(0.0, 1.0)) * length as f64).round() as u64;
    Some(crate::media::MediaCommand::SetPosition {
        identity: player.identity.clone(),
        owner: player.owner.clone(),
        track_id,
        position_micros: target,
    })
}

/// The dashboard's layout for one tab: pure page-local geometry (no
/// painting, no engine). Hit-test pointers against it after translating
/// them into page coordinates; [`paint_dashboard`] returns the
/// pixmap-translated layout for the router that prefers surface-local.
pub fn layout_dashboard(config: &BarConfig, model: &BarModel, tab: DashTab) -> DashLayout {
    let plan = plan_page(config, model, tab);
    let (width, depth) = tab.size();
    DashLayout {
        hole: (0.0, 0.0, width, depth),
        items: plan.items,
        cards: plan.cards,
        slider: plan.slider,
    }
}

/// Paints one tab's page into `pixmap` (the top strip's buffer, device
/// px) clipped to the shown `hole`, at `scale` (logical px × scale, the
/// rail's convention), and returns the pixmap-local hit layout.
///
/// The pixmap carries no paper: the drawer body's lit paper comes from
/// `frame::paint_strip` (the T5 bite); the page draws its cards over it,
/// exactly the rail-over-strip relationship. Pixels outside the hole —
/// below its shown depth, past its rounded inner corners, or outside
/// `from..to` on a clamped small screen — are never touched, so a
/// mid-animation page stays inside the planned spans.
pub fn paint_dashboard(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    config: &BarConfig,
    tab: DashTab,
    hole: DashHole,
    scale: f32,
) -> DashLayout {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let plan = plan_page(config, model, tab);
    let palette = DashPalette::of(config);
    let (width, height) = (pixmap.width(), pixmap.height());
    let layout = DashLayout {
        hole: (hole.from, 0.0, hole.to - hole.from, hole.depth),
        items: plan
            .items
            .iter()
            .map(|item| DashItem { rect: offset_rect(item.rect, hole.from), target: item.target.clone() })
            .collect(),
        cards: plan
            .cards
            .iter()
            .map(|card| DashCard { name: card.name, rect: offset_rect(card.rect, hole.from) })
            .collect(),
        slider: plan.slider.as_ref().map(|slider| DashSlider {
            groove: offset_rect(slider.groove, hole.from),
            identity: slider.identity.clone(),
            owner: slider.owner.clone(),
        }),
    };

    // The clip: the shown drawer box, square at the screen edge and
    // rounded into the body along the bottom (the frame's drawer radius,
    // the same fallback the notch outline uses). Everything below paints
    // through this mask, so a mid-animation page never leaves the hole.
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
    // fill_path REPLACES the mask buffer with the path's coverage; an
    // intersect against the fresh all-zero buffer would clip everything.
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
    draw_header(&mut page, config, tab);
    match tab {
        DashTab::Dashboard => draw_dashboard_tab(&mut page, config, model, &plan),
        DashTab::Media => draw_media_tab(&mut page, config, model, &plan),
        DashTab::Performance => draw_performance_tab(&mut page, config, model),
    }
    layout
}

fn offset_rect(rect: Rect, dx: f32) -> Rect {
    (rect.0 + dx, rect.1, rect.2, rect.3)
}

// --- planning -----------------------------------------------------------

/// One tab's page: hit items, display cards and the slider, page-local.
#[derive(Clone, Debug, Default)]
struct PagePlan {
    items: Vec<DashItem>,
    cards: Vec<DashCard>,
    slider: Option<DashSlider>,
}

fn tab_item(tab: DashTab, x: f32, y: f32, w: f32, h: f32) -> DashItem {
    DashItem { rect: (x, y, w, h), target: DashTarget::Tab(tab) }
}

fn transport_items(player: Option<&crate::media::PlayerState>, row: [(f32, f32, f32, f32); 3]) -> Vec<DashItem> {
    let Some(player) = player else { return Vec::new() };
    let (identity, owner) = (&player.identity, &player.owner);
    let bind = |rect, target| DashItem { rect, target };
    vec![
        bind(
            row[0],
            DashTarget::Previous { identity: identity.clone(), owner: owner.clone() },
        ),
        bind(
            row[1],
            DashTarget::PlayPause { identity: identity.clone(), owner: owner.clone() },
        ),
        bind(
            row[2],
            DashTarget::Next { identity: identity.clone(), owner: owner.clone() },
        ),
    ]
}

/// The pinned card grid, page-local (F17 T12, ref/4.png). Row one: the
/// weather card + the user card across the left column; row two: clock
/// + calendar + resource bars filling it exactly. The media card runs
/// down the right for both rows. The gaps are the reference's 13, and
/// 104 + 13 + 247 = 364 matches the media card's height, so the page
/// closes with no empty hole.
fn dashboard_cards() -> Vec<DashCard> {
    let (ww, wh) = WEATHER_SIZE;
    let (uw, uh) = USER_SIZE;
    let (cw, ch) = CLOCK_SIZE_CARD;
    let (kw, kh) = CALENDAR_SIZE;
    let (rw, rh) = RESOURCES_SIZE;
    let (mw, mh) = MEDIA_CARD_SIZE;
    let row2 = BODY_TOP + uh + BODY_GAP;
    vec![
        DashCard { name: "weather", rect: (PAD, BODY_TOP, ww, wh) },
        DashCard {
            name: "user",
            rect: (PAD + ww + BODY_GAP, BODY_TOP, uw, uh),
        },
        DashCard { name: "clock", rect: (PAD, row2, cw, ch) },
        DashCard {
            name: "calendar",
            rect: (PAD + cw + BODY_GAP, row2, kw, kh),
        },
        DashCard {
            name: "resources",
            rect: (PAD + cw + BODY_GAP + kw + BODY_GAP, row2, rw, rh),
        },
        DashCard {
            name: "media",
            rect: (PAD + DASH_BODY_W + BODY_GAP, BODY_TOP, mw, mh),
        },
    ]
}

/// The three transport buttons inside the dashboard tab's media card:
/// 32px boxes (icon 20 + 6 padding), 10 apart, centered in the card's
/// padded content, on the reference's row below the artists line.
fn card_transport_row() -> [(f32, f32, f32, f32); 3] {
    let x0 = PAD + DASH_BODY_W + BODY_GAP + 12.0 + (163.0 - (3.0 * 32.0 + 2.0 * 10.0)) / 2.0;
    [((x0), 298.0, 32.0, 32.0), (x0 + 42.0, 298.0, 32.0, 32.0), (x0 + 84.0, 298.0, 32.0, 32.0)]
}

/// The media page's transport: previous/next 32px beside the 46px play
/// disc at the reference's gap 18, centered in the 236px controls column.
fn page_transport_row() -> [(f32, f32, f32, f32); 3] {
    let x0 = CONTROLS_X + (CONTROLS_W - (2.0 * SMALL_BUTTON + BIG_BUTTON + 2.0 * 18.0)) / 2.0;
    [
        (x0, 181.0, SMALL_BUTTON, SMALL_BUTTON),
        (x0 + SMALL_BUTTON + 18.0, 174.0, BIG_BUTTON, BIG_BUTTON),
        (x0 + SMALL_BUTTON + 18.0 + BIG_BUTTON + 18.0, 181.0, SMALL_BUTTON, SMALL_BUTTON),
    ]
}

/// The media page's controls column origin: past the art ring stack.
const CONTROLS_X: f32 = PAD + 16.0 + RING_STACK.0 + 30.0;

fn plan_page(config: &BarConfig, model: &BarModel, tab: DashTab) -> PagePlan {
    let _ = config;
    let player = displayed_player(model);
    let mut plan = PagePlan::default();
    // The header: contiguous cells across the inner width, one per tab.
    let cell = (tab.size().0 - 2.0 * PAD) / DashTab::ALL.len() as f32;
    for (index, page) in DashTab::ALL.iter().enumerate() {
        plan.items.push(tab_item(*page, PAD + index as f32 * cell, 8.0, cell, TAB_H));
    }
    match tab {
        DashTab::Dashboard => {
            plan.cards = dashboard_cards();
            let row = card_transport_row();
            plan.items.extend(transport_items(player, row));
        }
        DashTab::Media => {
            plan.cards = vec![
                DashCard { name: "ring", rect: (PAD + 16.0, 98.0, RING_STACK.0, RING_STACK.1) },
                DashCard {
                    name: "transport",
                    rect: {
                        let row = page_transport_row();
                        (row[0].0, 174.0, row[2].0 + row[2].2 - row[0].0, BIG_BUTTON)
                    },
                },
                DashCard { name: "slider", rect: (CONTROLS_X + (CONTROLS_W - SLIDER_W) / 2.0, 228.0, SLIDER_W, 4.0) },
                DashCard { name: "player chip", rect: (CONTROLS_X, 268.0, CONTROLS_W, 26.0) },
                DashCard { name: "status", rect: (656.0, 273.0, 100.0, 16.0) },
            ];
            let row = page_transport_row();
            plan.items.extend(transport_items(player, row));
            if let Some(player) = player {
                plan.slider = Some(DashSlider {
                    groove: (CONTROLS_X + (CONTROLS_W - SLIDER_W) / 2.0, 228.0, SLIDER_W, 4.0),
                    identity: player.identity.clone(),
                    owner: player.owner.clone(),
                });
            }
        }
        DashTab::Performance => {
            // The three dials, upstream's row (the image's dial row).
            let layouts = dial_layouts();
            plan.cards = vec![
                DashCard { name: "gpu", rect: (layouts[0].0, layouts[0].1, layouts[0].2, layouts[0].2) },
                DashCard { name: "cpu", rect: (layouts[1].0, layouts[1].1, layouts[1].2, layouts[1].2) },
                DashCard { name: "memory", rect: (layouts[2].0, layouts[2].1, layouts[2].2, layouts[2].2) },
            ];
        }
    }
    plan
}

// --- painting -----------------------------------------------------------

/// One tab page's painter: every coordinate is page-local logical px and
/// this type maps it into the strip pixmap (device px) through the hole's
/// origin, the scale and the hole clip mask.
struct Page<'a> {
    pixmap: &'a mut tiny_skia::Pixmap,
    engine: &'a mut TextEngine,
    mask: &'a tiny_skia::Mask,
    palette: &'a DashPalette,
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

    /// A rounded rect whose rounding sits on the BOTTOM corners (the
    /// resource bars' bottom-anchored fill: the track is a full rounded
    /// rect, the fill grows from its flat-topped base).
    fn fill_bottom_rounded(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: [u8; 4]) {
        let r = r.min(w * 0.5).min(h);
        const K: f32 = 0.552_284_75;
        let k = r * (1.0 - K);
        let mut pb = PathBuilder::new();
        pb.move_to(self.dx(x), self.dy(y));
        pb.line_to(self.dx(x + w), self.dy(y));
        pb.line_to(self.dx(x + w), self.dy(y + h - r));
        pb.cubic_to(
            self.dx(x + w),
            self.dy(y + h - k),
            self.dx(x + w - k),
            self.dy(y + h),
            self.dx(x + w - r),
            self.dy(y + h),
        );
        pb.line_to(self.dx(x + r), self.dy(y + h));
        pb.cubic_to(
            self.dx(x + k),
            self.dy(y + h),
            self.dx(x),
            self.dy(y + h - k),
            self.dx(x),
            self.dy(y + h - r),
        );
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

    /// Draws a pixmap ASPECT-FITTED and centered inside a page-local
    /// rect, bilinear, through the hole mask (the bongo cat frames:
    /// transparency preserved, never letterboxed with painted bands —
    /// the fit leaves the card background visible around the frame).
    /// Whole-box only: a frame the shown hole cuts waits until it fits
    /// (the glyph painters' own rule).
    fn blit_fitted(&mut self, art: &tiny_skia::Pixmap, x: f32, y: f32, w: f32, h: f32) {
        if !self.fits(x, y, w, h) || art.width() == 0 || art.height() == 0 {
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

    /// Whether a page-local rect fits fully inside the shown hole. The
    /// reused unmasked glyph painters (transport glyphs, note fallback)
    /// only draw when their whole box is inside — never a leak past the
    /// box walls mid-animation.
    fn fits(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        (self.ox + x + w) * self.s <= self.wall * self.s && (y + h) * self.s <= self.clip
    }

    /// Draws decoded cover art centered at (`cx`, `cy`) in a `size`
    /// square, clipped to the disc's circle (S11: «la portada en el
    /// circulo completamente»): the art scales by its LONGER side and
    /// center-crops (any aspect covers the whole disc, non-square covers
    /// included — the loader's own shrink preserves aspect), pixels are
    /// edge-faded over a one-pixel anti-aliased circular clip, and the
    /// result is blitted through the hole mask. Used by both art discs.
    fn art(&mut self, art: &tiny_skia::Pixmap, cx: f32, cy: f32, size: f32) {
        let side = (size * self.s).ceil().max(1.0) as u32;
        let Some(mut scratch) = tiny_skia::Pixmap::new(side, side) else { return };
        // Cover, not fit: the longer source side fills the square, the
        // shorter overflows and is cropped away on both sides.
        let scale = (side as f32 / art.width() as f32)
            .max(side as f32 / art.height() as f32);
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let dx = (side as f32 - art.width() as f32 * scale) / 2.0;
        let dy = (side as f32 - art.height() as f32 * scale) / 2.0;
        let paint = tiny_skia::PixmapPaint {
            quality: tiny_skia::FilterQuality::Bilinear,
            ..tiny_skia::PixmapPaint::default()
        };
        let transform = tiny_skia::Transform::from_translate(dx, dy).pre_scale(scale, scale);
        scratch.draw_pixmap(0, 0, art.as_ref(), &paint, transform, None);
        // Anti-aliased circular clip: edge coverage over one pixel around
        // the rim (premultiplied RGBA — every channel scales with the
        // pixel's own alpha so the premultiplied invariant holds).
        let radius = side as f32 / 2.0;
        let data = scratch.data_mut();
        for y in 0..side {
            let py = y as f32 + 0.5 - radius;
            for x in 0..side {
                let px = x as f32 + 0.5 - radius;
                let dist = (px * px + py * py).sqrt();
                let coverage = (radius - dist + 0.5).clamp(0.0, 1.0);
                if coverage < 1.0 {
                    let at = ((y * side + x) * 4) as usize;
                    for channel in 0..4 {
                        data[at + channel] = (data[at + channel] as f32 * coverage).round() as u8;
                    }
                }
            }
        }
        let ox = (self.dx(cx) - radius).round() as i32;
        let oy = (self.dy(cy) - radius).round() as i32;
        self.pixmap.draw_pixmap(
            ox,
            oy,
            scratch.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            Some(self.mask),
        );
    }

    /// The spectrum crown (S11): one radial bar per height, radiating
    /// from just past the cover disc to the ring stack's edge, in accent,
    /// with rounded caps (upstream CoverVisualiser's geometry: inner end
    /// = cover edge + spacing + half the stroke, length = height × the
    /// remaining stack magnitude) — and upstream's 1e-2 floor so quiet
    /// heights still show their stub. Angles run 0..2π from +x, y down.
    fn crown(
        &mut self,
        values: &[f32],
        cx: f32,
        cy: f32,
        cover_radius: f32,
        max_radius: f32,
        width: f32,
        color: [u8; 4],
    ) {
        let count = values.len().max(1) as f32;
        let spacing = 4.0; // upstream Tokens.spacing.small
        let start = cover_radius + spacing + width / 2.0;
        let max_len = (max_radius - start).max(0.0);
        for (index, value) in values.iter().enumerate() {
            let angle = index as f32 * std::f32::consts::TAU / count;
            let (cos, sin) = (angle.cos(), angle.sin());
            let inner = start;
            let outer = inner + value.max(1e-2) * max_len;
            self.stroke_polyline(
                &[(cx + inner * cos, cy + inner * sin), (cx + outer * cos, cy + outer * sin)],
                width,
                color,
            );
        }
    }

    /// One glyph from the horizontal bar's media set, drawn at its own
    /// size: `draw_*_glyph`'s stroke box is 16 logical px, so `size` is
    /// the requested glyph box and the multiplier follows. The reused
    /// glyph painters rasterize unmasked, so a glyph the shown depth cuts
    /// waits until it fits (a mid-animation pop no wider than the glyph).
    fn glyph(&mut self, glyph: super::MediaGlyph, cx: f32, cy: f32, size: f32, color: [u8; 4]) {
        if !self.fits(cx - size / 2.0, cy - size / 2.0, size, size) {
            return;
        }
        let s = self.s * (size / 16.0);
        let (dx, dy) = (self.dx(cx), self.dy(cy));
        match glyph {
            super::MediaGlyph::Play => draw_play_glyph(self.pixmap, dx, dy, s, color),
            super::MediaGlyph::Pause => draw_pause_glyph(self.pixmap, dx, dy, s, color),
            super::MediaGlyph::Previous => draw_previous_glyph(self.pixmap, dx, dy, s, color),
            super::MediaGlyph::Next => draw_next_glyph(self.pixmap, dx, dy, s, color),
        }
    }

    /// Text with its line box top at (`x`, `y`) page-local. Lines fully
    /// inside the hole draw straight through the engine; lines the hole
    /// cuts — past its shown depth, or beyond its walls on a clamped
    /// screen — rasterize into a scratch canvas and blit only their
    /// inside pixels.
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

    /// Text centered in a box, the rail's `draw_centered`.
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
}

/// Elides `text` with a trailing ellipsis until it measures within `max`
/// at `scale` (the rail's `fit_title`, mirrored for the dashboard).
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
/// pixels inside the hole box `[x_min, x_max) × y < y_max` (device px)
/// with premultiplied-over blending — the clamped tail of a text line
/// the shown hole cuts.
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

/// The shown drawer box as one closed path: square at the screen edge,
/// rounded into the body along the bottom.
fn box_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.min(w * 0.5).min(h * 0.5);
    const K: f32 = 0.552_284_75;
    let mut pb = PathBuilder::new();
    if r <= 0.01 {
        pb.push_rect(tiny_skia_path_types_rect(x, y, w, h));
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

fn tiny_skia_path_types_rect(x: f32, y: f32, w: f32, h: f32) -> tiny_skia::Rect {
    tiny_skia::Rect::from_xywh(x, y, w, h).expect("positive rect")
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

/// The header: one tab button per page (icon 18 + gap 8 + label), the 1px
/// divider rule and the active tab's 3px accent underline spanning icon +
/// gap + label — the reference `header`.
fn draw_header(p: &mut Page, config: &BarConfig, tab: DashTab) {
    let pal = p.palette;
    let inner = tab.size().0 - 2.0 * PAD;
    let cell = inner / DashTab::ALL.len() as f32;
    let sans15 = sans_spec(config, 15.0);
    for (index, page) in DashTab::ALL.iter().enumerate() {
        let active = *page == tab;
        let tint = if active { rgba(pal.accent) } else { rgba(pal.ink) };
        let label = page.name();
        let cell_x = PAD + index as f32 * cell;
        // The reference stacks the icon above the label, both centered
        // in the cell (the image's header).
        draw_tab_icon(p, *page, cell_x + cell / 2.0, 17.0, tint);
        p.centered(label, cell_x, cell, 29.0, sans15, tint);
        if active {
            // The underline hugs the label's width, right under it.
            let width = p.engine.measure(label, sans15, p.s) / p.s + 16.0;
            fill_top_rounded(p, cell_x + (cell - width) / 2.0, 50.0, width, 3.0, 3.0, rgba(pal.accent));
        }
    }
    p.fill_rounded(PAD, HEADER - 1.0, inner, 1.0, 0.0, rgba(pal.divider));
}

fn fill_top_rounded(p: &mut Page, x: f32, y: f32, w: f32, h: f32, r: f32, color: [u8; 4]) {
    let r = r.min(w * 0.5).min(h);
    const K: f32 = 0.552_284_75;
    let k = r * (1.0 - K);
    let (dx, dy, s) = (p.dx(x), p.dy(y), p.s);
    let mut pb = PathBuilder::new();
    pb.move_to(dx, dy + r * s);
    pb.cubic_to(dx, dy + k * s, dx + k * s, dy, dx + r * s, dy);
    pb.line_to(dx + (w - r) * s, dy);
    pb.cubic_to(dx + (w - k) * s, dy, dx + w * s, dy + k * s, dx + w * s, dy + r * s);
    pb.line_to(dx + w * s, dy + h * s);
    pb.line_to(dx, dy + h * s);
    pb.close();
    if let Some(path) = pb.finish() {
        p.pixmap.fill_path(
            &path,
            &solid_paint(color),
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            Some(p.mask),
        );
    }
}

/// The header's hand-drawn 18px glyphs: a view grid and the eighth note
/// (the rail's media stand-in).
fn draw_tab_icon(p: &mut Page, tab: DashTab, cx: f32, cy: f32, color: [u8; 4]) {
    match tab {
        DashTab::Dashboard => {
            for (x, y) in [(cx - 8.0, cy - 8.0), (cx + 1.0, cy - 8.0), (cx - 8.0, cy + 1.0), (cx + 1.0, cy + 1.0)] {
                p.fill_rounded(x, y, 7.0, 7.0, 1.5, color);
            }
        }
        DashTab::Media => {
            p.fill_circle(cx - 2.2, cy + 4.2, 2.8, color);
            p.stroke_polyline(&[(cx + 0.4, cy + 3.8), (cx + 0.4, cy - 5.5)], 1.6, color);
            p.stroke_polyline(&[(cx + 0.4, cy - 5.5), (cx + 5.2, cy - 3.4)], 1.6, color);
        }
        DashTab::Performance => {
            // A gauge: the reference's speedometer icon.
            p.stroke_arc(cx, cy, 6.2, 135.0, 405.0, 2.2, color);
            p.stroke_polyline(&[(cx, cy), (cx + 3.4, cy - 3.4)], 2.2, color);
            p.fill_circle(cx, cy, 1.6, color);
        }
    }
}


// ---------------------------------------------------------------- dashboard

fn draw_dashboard_tab(
    p: &mut Page,
    config: &BarConfig,
    model: &BarModel,
    plan: &PagePlan,
) {
    let pal = p.palette;
    let card_model = displayed_player(model)
        .map(|player| media_panel::panel_card(player, model.media_art.clone()));
    for card in &plan.cards {
        let (x, y, w, h) = card.rect;
        p.fill_rounded(x, y, w, h, CARD_RADIUS, rgba(pal.card));
    }
    draw_weather_card(p, config, model);
    draw_user_card(p, config, model);
    draw_clock_card(p, config, model);
    draw_calendar_card(p, config, model);
    draw_resources_card(p, config, model);
    draw_media_card(p, config, model, card_model.as_ref());
}

/// The weather card (F17 T12 S16-S17): the condition glyph, the big
/// temperature and the one-line description — Open-Meteo's snapshot
/// from the model. Nothing loaded (disabled, offline, no city) draws
/// the honest placeholder: a dash, "Sin datos", the unknown glyph.
fn draw_weather_card(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let pal = p.palette;
    let (wx, wy, ww, _) = {
        let (w, h) = WEATHER_SIZE;
        (PAD, BODY_TOP, w, h)
    };
    let snapshot = model.weather;
    let icon_cx = wx + 44.0;
    let icon_cy = wy + 50.0;
    draw_weather_icon(p, snapshot.map(|s| s.icon()), icon_cx, icon_cy, rgba(pal.accent));
    let text_x = wx + 86.0;
    let text_w = ww - 86.0 - 10.0;
    let temp = snapshot
        .and_then(|s| s.temp_c)
        .map(|c| format!("{}°C", c.round() as i32))
        .unwrap_or_else(|| "—".to_string());
    p.centered(&temp, text_x, text_w, wy + 20.0, sans_spec(config, 30.0), rgba(pal.accent_deep));
    let description = snapshot.map_or("Sin datos", |s| s.description());
    let description = p.elide(description, sans_spec(config, 14.0), text_w);
    p.centered(&description, text_x, text_w, wy + 64.0, sans_spec(config, 14.0), rgba(pal.muted));
}

/// The weather card's hand-drawn glyphs (the rail's deterministic-glyph
/// rule): sun, cloud families, precipitation and the unknown dash.
fn draw_weather_icon(p: &mut Page, icon: Option<crate::weather::Icon>, cx: f32, cy: f32, color: [u8; 4]) {
    use crate::weather::Icon;
    let cloud = |p: &mut Page, cx: f32, cy: f32, color: [u8; 4]| {
        // One puffy outline: left bump, top bump, right bump, flat base.
        p.stroke_arc(cx - 5.5, cy + 2.0, 4.5, 90.0, 305.0, 2.0, color);
        p.stroke_arc(cx + 1.5, cy - 1.5, 5.5, 200.0, 360.0, 2.0, color);
        p.stroke_arc(cx + 6.5, cy + 2.5, 3.8, 215.0, 90.0, 2.0, color);
        p.stroke_polyline(&[(cx - 10.0, cy + 6.5), (cx + 10.0, cy + 6.5)], 2.0, color);
    };
    match icon {
        Some(Icon::Clear) => {
            p.fill_circle(cx, cy, 6.5, color);
            for angle in (0..8).map(|i| i as f32 * 45.0) {
                let rad = angle.to_radians();
                let (cos, sin) = (rad.cos(), rad.sin());
                p.stroke_polyline(
                    &[(cx + cos * 9.5, cy + sin * 9.5), (cx + cos * 13.0, cy + sin * 13.0)],
                    2.0,
                    color,
                );
            }
        }
        Some(Icon::PartlyCloudy) => {
            // Small sun peeking over the cloud's left shoulder.
            p.fill_circle(cx - 4.0, cy - 6.0, 4.5, color);
            p.stroke_polyline(&[(cx - 11.0, cy - 6.0), (cx - 13.5, cy - 6.0)], 1.8, color);
            p.stroke_polyline(&[(cx - 4.0, cy - 13.0), (cx - 4.0, cy - 15.0)], 1.8, color);
            cloud(p, cx + 2.0, cy + 4.0, color);
        }
        Some(Icon::Cloudy) => cloud(p, cx, cy, color),
        Some(Icon::Fog) => {
            for (offset, width) in [(-4.0, 20.0), (0.0, 24.0), (4.0, 18.0)] {
                p.stroke_polyline(
                    &[(cx - width / 2.0, cy + offset), (cx + width / 2.0, cy + offset)],
                    2.0,
                    color,
                );
            }
        }
        Some(Icon::Drizzle) => {
            cloud(p, cx, cy - 3.0, color);
            for (dx, dy) in [(-4.0, 8.0), (2.0, 8.0)] {
                p.stroke_polyline(&[(cx + dx, cy + dy), (cx + dx, cy + dy + 3.0)], 2.0, color);
            }
        }
        Some(Icon::Rain) => {
            cloud(p, cx, cy - 3.0, color);
            for dx in [-5.0, 0.0, 5.0] {
                p.stroke_polyline(
                    &[(cx + dx, cy + 8.0), (cx + dx - 1.5, cy + 13.0)],
                    2.0,
                    color,
                );
            }
        }
        Some(Icon::Snow) => {
            cloud(p, cx, cy - 3.0, color);
            for dx in [-4.0, 3.0] {
                let (sx, sy) = (cx + dx, cy + 10.5);
                for angle in (0..3).map(|i| i as f32 * 60.0) {
                    let rad = angle.to_radians();
                    p.stroke_polyline(
                        &[
                            (sx - rad.cos() * 2.8, sy - rad.sin() * 2.8),
                            (sx + rad.cos() * 2.8, sy + rad.sin() * 2.8),
                        ],
                        1.4,
                        color,
                    );
                }
            }
        }
        Some(Icon::Thunder) => {
            cloud(p, cx, cy - 3.0, color);
            p.stroke_polyline(
                &[
                    (cx + 1.0, cy + 6.5),
                    (cx - 2.5, cy + 10.5),
                    (cx + 0.5, cy + 10.5),
                    (cx - 3.0, cy + 15.0),
                ],
                2.0,
                color,
            );
        }
        _ => {
            // No observation: the honest unknown — one short dash.
            p.stroke_polyline(&[(cx - 8.0, cy), (cx + 8.0, cy)], 2.4, color);
        }
    }
}

/// The user card (F17 T12): the `~/.face` avatar in its disc (the
/// reference's initial fallback when the face is missing), then the
/// three real rows — distro, compositor, uptime. A row whose value the
/// machine did not answer keeps the no-data dash; nothing is invented.
fn draw_user_card(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let pal = p.palette;
    let ux = PAD + WEATHER_SIZE.0 + BODY_GAP;
    let uy = BODY_TOP;
    let avatar_r = 38.0;
    let avatar_cx = ux + 14.0 + avatar_r;
    let avatar_cy = uy + 14.0 + avatar_r;
    p.fill_circle(avatar_cx, avatar_cy, avatar_r, rgba(pal.accent));
    match model.avatar.as_deref() {
        Some(face) => {
            // The photo covers the disc with the art path's circular
            // clip and aspect-preserving crop (the media cover's rule).
            p.art(face, avatar_cx, avatar_cy, avatar_r * 2.0);
        }
        None => {
            // The fallback initial: the login name's first letter, or
            // the reference's own "i" when even that is unknown.
            let initial = std::env::var("USER")
                .ok()
                .and_then(|user| user.chars().next())
                .map(|c| c.to_lowercase().to_string())
                .unwrap_or_else(|| "i".to_string());
            let size = 34.0;
            p.centered(
                &initial,
                avatar_cx - avatar_r,
                avatar_r * 2.0,
                avatar_cy - line_height(size) / 2.0,
                sans_spec(config, size),
                rgba(pal.on_accent),
            );
        }
    }
    let sans16 = sans_spec(config, 16.0);
    let sans15 = sans_spec(config, 15.0);
    let colon = p.engine.measure(":", sans16, p.s) / p.s;
    let rows_x = ux + 14.0 + avatar_r * 2.0 + 16.0;
    let values_max = ux + USER_SIZE.0 - 12.0 - (rows_x + 24.0 + colon + 8.0);
    for (row, (tint, glyph, value)) in [
        (rgba(pal.accent), Glyph16::Flag, model.user.distro.as_str()),
        (rgba(pal.accent), Glyph16::Multitask, model.user.compositor.as_str()),
        (rgba(pal.olive), Glyph16::Alarm, model.user.uptime.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        let top = uy + 16.0 + row as f32 * 27.0;
        draw_glyph16(p, glyph, rows_x + 8.0, top + 9.0, tint);
        p.text(":", rows_x + 24.0, top - 0.5, sans16, rgba(pal.ink));
        let value = if value.is_empty() { "—" } else { value };
        let value = p.elide(value, sans15, values_max);
        p.text(value.as_str(), rows_x + 24.0 + colon + 8.0, top, sans15, rgba(pal.ink));
    }
}

/// The resource bars card (F17 T12, ref/4.png): CPU, memory and root
/// storage as three vertical tracks filling bottom-up, each with its
/// icon below. The bars read the stats sampler's latest snapshot — the
/// same source the Performance dials use. A missing sample keeps an
/// empty track plus a small dash: honest no-data, never a fake 0%.
fn draw_resources_card(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let pal = p.palette;
    let rx = PAD + CLOCK_SIZE_CARD.0 + BODY_GAP + CALENDAR_SIZE.0 + BODY_GAP;
    let ry = BODY_TOP + USER_SIZE.1 + BODY_GAP;
    let centers = [rx + 21.0, rx + 48.0, rx + 75.0];
    let (bar_top, bar_bottom, bar_w) = (ry + 22.0, ry + 168.0, 13.0);
    let fractions = model.system.map(|stats| {
        [stats.cpu_load, stats.memory_fraction, stats.disk_fraction]
    });
    let fills = [rgba(pal.accent), rgba(pal.olive), rgba(pal.umber)];
    let icons = [ResourceGlyph::Cpu, ResourceGlyph::Memory, ResourceGlyph::Disk];
    for (index, &cx) in centers.iter().enumerate() {
        let track_top = bar_top;
        let track_h = bar_bottom - bar_top;
        p.fill_rounded(cx - bar_w / 2.0, track_top, bar_w, track_h, bar_w / 2.0, rgba(pal.track));
        let fraction = fractions.and_then(|f| f[index]);
        if let Some(fraction) = fraction {
            let clamped = fraction.clamp(0.0, 1.0);
            let fill_h = (track_h * clamped).max(bar_w);
            p.fill_bottom_rounded(
                cx - bar_w / 2.0,
                bar_bottom - fill_h,
                bar_w,
                fill_h,
                bar_w / 2.0,
                fills[index],
            );
        } else {
            // No sample yet: a centered dash inside the track.
            p.stroke_polyline(
                &[(cx - 4.0, (track_top + bar_bottom) / 2.0), (cx + 4.0, (track_top + bar_bottom) / 2.0)],
                2.0,
                rgba(pal.muted),
            );
        }
        draw_resource_glyph(p, icons[index], cx, ry + 194.0, rgba(pal.ink));
    }
    let _ = config;
}

/// The resource card's hand-drawn 16px icons: a gear (CPU), a RAM chip
/// (memory) and a disk drive (storage).
fn draw_resource_glyph(p: &mut Page, glyph: ResourceGlyph, cx: f32, cy: f32, color: [u8; 4]) {
    match glyph {
        ResourceGlyph::Cpu => {
            // Gear: rim, eight teeth, hub dot.
            p.stroke_arc(cx, cy, 5.0, 0.0, 360.0, 2.0, color);
            for angle in (0..8).map(|i| i as f32 * 45.0) {
                let rad = angle.to_radians();
                let (cos, sin) = (rad.cos(), rad.sin());
                p.stroke_polyline(
                    &[(cx + cos * 6.0, cy + sin * 6.0), (cx + cos * 8.0, cy + sin * 8.0)],
                    2.0,
                    color,
                );
            }
            p.fill_circle(cx, cy, 1.6, color);
        }
        ResourceGlyph::Memory => {
            // Chip: body, notch, three pins.
            p.stroke_polyline(
                &[
                    (cx - 7.0, cy - 4.5),
                    (cx + 7.0, cy - 4.5),
                    (cx + 7.0, cy + 2.5),
                    (cx - 7.0, cy + 2.5),
                    (cx - 7.0, cy - 4.5),
                ],
                1.6,
                color,
            );
            p.stroke_polyline(&[(cx - 4.0, cy - 1.0), (cx + 4.0, cy - 1.0)], 1.4, color);
            for dx in [-4.0, 0.0, 4.0] {
                p.stroke_polyline(&[(cx + dx, cy + 2.5), (cx + dx, cy + 6.0)], 1.6, color);
            }
        }
        ResourceGlyph::Disk => {
            // Drive: body, activity dot, slot line.
            p.stroke_polyline(
                &[
                    (cx - 8.0, cy - 4.0),
                    (cx + 8.0, cy - 4.0),
                    (cx + 8.0, cy + 4.0),
                    (cx - 8.0, cy + 4.0),
                    (cx - 8.0, cy - 4.0),
                ],
                1.6,
                color,
            );
            p.fill_circle(cx + 4.5, cy, 1.6, color);
            p.stroke_polyline(&[(cx - 5.0, cy), (cx + 1.0, cy)], 1.4, color);
        }
    }
}

/// The clock card: the model's HH over MM in accent-deep digits, three
/// accent separator dots, and the date line — the reference `clock_card`
/// fed from the same strings the bar's clock module renders.
fn draw_clock_card(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let pal = p.palette;
    let (hours, minutes) = match model.time_text.split_once(':') {
        Some((h, m)) => (h.to_string(), Some(m.to_string())),
        None => (model.time_text.clone(), None),
    };
    let words: Vec<&str> = model.date_text.split_whitespace().collect();
    let date = (words.len() >= 2)
        .then(|| format!("{}, {}", words[0], words[words.len() - 2]));
    let x0 = PAD;
    let card_y = BODY_TOP + USER_SIZE.1 + BODY_GAP;
    let big = sans_spec(config, 30.0);
    let deep = rgba(pal.accent_deep);
    let accent = rgba(pal.accent);
    let digits_y = card_y + (CLOCK_SIZE_CARD.1 - (36.0 + 8.0 + 7.0 + 8.0 + 36.0 + 6.0 + 18.0)) / 2.0;
    p.centered(&hours, x0, CLOCK_SIZE_CARD.0, digits_y, big, deep);
    // Three 7px dots, gap 5, centered.
    let dots_w = 3.0 * 7.0 + 2.0 * 5.0;
    let dot0 = x0 + (CLOCK_SIZE_CARD.0 - dots_w) / 2.0 + 3.5;
    let dots_cy = digits_y + 36.0 + 8.0 + 3.5;
    for i in 0..3 {
        p.fill_circle(dot0 + i as f32 * 12.0, dots_cy, 3.5, accent);
    }
    if let Some(minutes) = minutes.as_deref() {
        p.centered(minutes, x0, CLOCK_SIZE_CARD.0, digits_y + 59.0, big, deep);
    }
    if let Some(date) = date.as_deref() {
        p.centered(date, x0, CLOCK_SIZE_CARD.0, digits_y + 101.0, sans_spec(config, 15.0), rgba(pal.muted));
    }
}

/// The month calendar: Mon-first weekday headers over a 42-cell grid,
/// adjacent-month days dimmed (ref/4.png), today on its accent disc.
/// Without a known day only the headers draw — no month is invented.
fn draw_calendar_card(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let pal = p.palette;
    let x0 = PAD + CLOCK_SIZE_CARD.0 + BODY_GAP;
    let card_y = BODY_TOP + USER_SIZE.1 + BODY_GAP;
    let col = (CALENDAR_SIZE.0 - 2.0 * 12.0) / 7.0;
    let sans15 = sans_spec(config, 15.0);
    let headers_y = card_y + (CALENDAR_SIZE.1 - (29.0 + 6.0 * 31.0)) / 2.0 + (29.0 - line_height(15.0)) / 2.0;
    for (index, name) in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].iter().enumerate() {
        p.centered(
            name,
            x0 + 12.0 + index as f32 * col,
            col,
            headers_y,
            sans15,
            rgba(pal.ink),
        );
    }
    let Some((year, month, day)) = model.today else { return };
    // The centered grid: headers 29, six 31px rows.
    let rows0 = card_y + (CALENDAR_SIZE.1 - (29.0 + 6.0 * 31.0)) / 2.0 + 29.0 + 1.0;
    for (row, week) in month_cells(year, month).iter().enumerate() {
        for (col_i, (cell_day, in_month)) in week.iter().enumerate() {
            let cell_x = x0 + 12.0 + col_i as f32 * col + (col - 30.0) / 2.0;
            let cell_y = rows0 + row as f32 * 31.0;
            let today = *in_month && *cell_day == day;
            let (color, text_color) = if today {
                (rgba(pal.accent), rgba(pal.on_accent))
            } else if *in_month {
                (rgba(pal.ink), rgba(pal.ink))
            } else {
                // Adjacent-month days read dimmed, like the image.
                (rgba(pal.muted), rgba(pal.muted))
            };
            if today {
                p.fill_circle(cell_x + 15.0, cell_y + 15.0, 15.0, color);
            }
            p.centered(&cell_day.to_string(), cell_x, 30.0, cell_y + 6.0, sans15, text_color);
        }
    }
}

/// Six Monday-first weeks of (day, in_current_month) cells for the
/// month grid — the shell's `calendar_grid` shape widened with the
/// adjacent-month tail days the reference dims. Pure chrono math.
fn month_cells(year: i32, month: u32) -> Vec<Vec<(u32, bool)>> {
    use chrono::Datelike;
    let first_this = chrono::NaiveDate::from_ymd_opt(year, month, 1).expect("valid month");
    let first_prev = if month == 1 {
        chrono::NaiveDate::from_ymd_opt(year - 1, 12, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(year, month - 1, 1)
    }
    .expect("valid previous month");
    let first_next = if month == 12 {
        chrono::NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .expect("valid next month");
    let prev_days = (first_this - first_prev).num_days() as u32;
    let days_in_month = (first_next - first_this).num_days() as u32;
    let lead = first_this.weekday().num_days_from_monday() as u32;
    let mut cells: Vec<(u32, bool)> = Vec::with_capacity(42);
    for day in (prev_days - lead + 1)..=prev_days {
        cells.push((day, false));
    }
    for day in 1..=days_in_month {
        cells.push((day, true));
    }
    let mut next_day = 1u32;
    while cells.len() < 42 {
        cells.push((next_day, false));
        next_day += 1;
    }
    cells.chunks(7).map(|chunk| chunk.to_vec()).collect()
}

/// The dashboard tab's media card: the progress ring around the art disc,
/// the track's three lines, the transport row and the name seal.
fn draw_media_card(
    p: &mut Page,
    config: &BarConfig,
    model: &BarModel,
    card: Option<&media_panel::MediaCardModel>,
) {
    let pal = p.palette;
    let x0 = PAD + DASH_BODY_W + BODY_GAP;
    let stack_cx = x0 + 12.0 + 163.0 / 2.0;
    let stack_cy = BODY_TOP + 16.0 + 66.0;
    p.stroke_arc(stack_cx, stack_cy, CARD_RING_R, 0.0, 360.0, 3.0, rgba(pal.track));
    let progress = progress_of(model);
    if progress > 0.0 {
        p.stroke_arc(
            stack_cx,
            stack_cy,
            CARD_RING_R,
            -90.0,
            -90.0 + progress * 360.0,
            3.0,
            rgba(pal.accent),
        );
    }
    // Artwork rides with the art hand-off; the reference's own folder-music
    // fallback draws until then.
    draw_art_disc(p, stack_cx, stack_cy, 112.0, model.media_art.as_deref());
    let sans16 = sans_spec(config, 16.0);
    let sans14 = sans_spec(config, 14.0);
    let sans15 = sans_spec(config, 15.0);
    let content_x = x0 + 12.0;
    let content_w = 163.0;
    let title = card.map_or_else(|| "Nothing playing".to_string(), |card| card.title.clone());
    let title = p.elide(&title, sans16, 160.0);
    p.centered(&title, content_x, content_w, 232.0, sans16, rgba(pal.accent));
    if let Some(album) = displayed_player(model)
        .map(|player| player.track.album.clone())
        .filter(|album| !album.is_empty())
    {
        let album = p.elide(&album, sans14, 160.0);
        p.centered(&album, content_x, content_w, 255.0, sans14, rgba(pal.muted));
    }
    if let Some(card) = card {
        if !card.artists.is_empty() {
            let artists = p.elide(&card.artists, sans15, 160.0);
            p.centered(&artists, content_x, content_w, 276.0, sans15, rgba(pal.ink));
        }
    }
    // The transport row: playing shows pause, paused shows play; missing
    // capability draws the dimmed glyph (the bar media button's rule).
    let playing = card.is_some_and(|card| card.status == PlaybackStatus::Playing);
    let row = card_transport_row();
    let middle = if playing { super::MediaGlyph::Pause } else { super::MediaGlyph::Play };
    draw_transport_button(p, card, row[0], super::MediaGlyph::Previous, DashButton::Previous, 20.0);
    draw_transport_button(p, card, row[1], middle, DashButton::PlayPause, 20.0);
    draw_transport_button(p, card, row[2], super::MediaGlyph::Next, DashButton::Next, 20.0);
    // The card's foot: the bongo cat when the toggle is on and the
    // frames decoded (frozen at the pace's frame when paused — the
    // upstream AnimatedImage's rule); otherwise the cinnabar name seal
    // (the toggle off, an undecodable asset) keeps the card dressed.
    let bongo_enabled = config.document.dashboard.bongo_cat;
    match (bongo_enabled, model.bongo.as_deref()) {
        (true, Some(frames)) => {
            let frame = frames.get(model.bongo_frame % frames.len().max(1));
            if let Some(frame) = frame {
                let bx = x0 + 12.0;
                let by = 338.0;
                p.blit_fitted(frame, bx, by, 163.0, 82.0);
            }
        }
        _ => draw_seal(p, x0 + 12.0 + (163.0 - 46.0) / 2.0, 358.0, 46.0),
    }
}

/// One art disc: the CARD circle with the loaded cover, or the reference's
/// note fallback while nothing has loaded.
fn draw_art_disc(p: &mut Page, cx: f32, cy: f32, size: f32, art: Option<&tiny_skia::Pixmap>) {
    let pal = p.palette;
    p.fill_circle(cx, cy, size / 2.0, rgba(pal.card));
    if !p.fits(cx - size / 2.0, cy - size / 2.0, size, size) {
        return;
    }
    match art {
        Some(art) => p.art(art, cx, cy, size),
        None => draw_note_placeholder(
            p.pixmap,
            p.dx(cx - size / 2.0),
            p.dy(cy - size / 2.0),
            size * p.s,
            size * p.s,
            rgba(pal.faint),
            p.s,
        ),
    }
}

/// The transport buttons shared by the media card and the media page:
/// one entry per drawn button. Missing capability dims the glyph; the
/// press mapping lives in [`transport_press`].
fn draw_transport_button(
    p: &mut Page,
    card: Option<&media_panel::MediaCardModel>,
    rect: Rect,
    glyph: super::MediaGlyph,
    which: DashButton,
    size: f32,
) {
    let pal = p.palette;
    let enabled = card
        .map(|card| transport_press_card(card, which).is_some())
        .unwrap_or(false);
    let tint = if enabled { rgba(pal.ink) } else { dimmed(pal.ink) };
    p.glyph(glyph, rect.0 + rect.2 / 2.0, rect.1 + rect.3 / 2.0, size, tint);
}

/// The press one dashboard button means for a rendered card — the same
/// mapping as [`transport_press`], keyed off the card snapshot.
fn transport_press_card(card: &media_panel::MediaCardModel, which: DashButton) -> Option<crate::media::MediaCommand> {
    let fake = crate::media::PlayerState {
        identity: card.identity.clone(),
        owner: card.owner.clone(),
        status: card.status,
        can_play: card.can_play,
        can_pause: card.can_pause,
        can_go_next: card.can_go_next,
        can_go_previous: card.can_go_previous,
        ..Default::default()
    };
    transport_press(&fake, which)
}

/// The cinnabar name seal, the stamp an ink painting is signed with. The
/// reference rotates it -4°; the glyph painter here rasterizes upright, so
/// the seal draws square.
fn draw_seal(p: &mut Page, x: f32, y: f32, size: f32) {
    let pal = p.palette;
    let inset = (size * 0.08).round();
    let ring = (size / 48.0).max(1.0);
    let ring_color = crate::theme::Rgba::rgba(pal.on_accent.r, pal.on_accent.g, pal.on_accent.b, 140);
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

// -------------------------------------------------------------------- media

fn draw_media_tab(p: &mut Page, config: &BarConfig, model: &BarModel, plan: &PagePlan) {
    let pal = p.palette;
    let player = displayed_player(model);
    let card = player.map(|player| media_panel::panel_card(player, None));
    // The spectrum crown (S11): while a player shows, radial bars ring
    // the cover — live heights when cava feeds one, the deterministic
    // static profile when the optional cava is absent or died (ONE log
    // is the wiring's business, never a second ring shape). Nothing
    // playing keeps the reference's plain track ring as the placeholder.
    if card.is_some() {
        p.crown(
            model.spectrum.as_ref().unwrap_or_else(|| crate::spectrum::static_values()),
            157.0,
            223.0,
            70.0,
            125.0,
            5.0,
            rgba(pal.accent),
        );
    } else {
        p.stroke_arc(157.0, 223.0, 85.0, 0.0, 360.0, 5.0, rgba(pal.track));
    }
    // The art disc (no border ring under a loaded cover — S11 wants no
    // ring of background around the art; the fallback keeps it).
    if model.media_art.is_none() {
        p.fill_circle(157.0, 223.0, 70.0, rgba(pal.card));
        p.stroke_arc(157.0, 223.0, 70.0, 0.0, 360.0, 4.0, rgba(pal.surface));
    }
    draw_art_disc(p, 157.0, 223.0, 140.0, model.media_art.as_deref());
    let sans17 = sans_spec(config, 17.0);
    let sans14 = sans_spec(config, 14.0);
    let sans13 = sans_spec(config, 13.0);
    let title = card.as_ref().map_or_else(
        || "Nothing playing".to_string(),
        |card| card.title.clone(),
    );
    let title = p.elide(&title, sans17, 226.0);
    p.centered(&title, CONTROLS_X, CONTROLS_W, 98.0, sans17, rgba(pal.ink));
    let album = displayed_player(model)
        .map(|player| player.track.album.clone())
        .unwrap_or_default();
    if !album.is_empty() {
        let album = p.elide(&album, sans14, 226.0);
        p.centered(&album, CONTROLS_X, CONTROLS_W, 124.0, sans14, rgba(pal.muted));
    }
    let artists = card.as_ref().map(|card| card.artists.clone()).unwrap_or_default();
    if !artists.is_empty() {
        let artists = p.elide(&artists, sans14, 226.0);
        p.centered(&artists, CONTROLS_X, CONTROLS_W, 147.0, sans14, rgba(pal.accent));
    }
    // The big transport: the 46px accent disc around the play glyph, the
    // 32px previous/next beside it.
    let playing = card.as_ref().is_some_and(|card| card.status == PlaybackStatus::Playing);
    let middle = if playing { super::MediaGlyph::Pause } else { super::MediaGlyph::Play };
    let row = page_transport_row();
    {
        let rect = row[1];
        let active = card
            .as_ref()
            .map(|card| transport_press_card(card, DashButton::PlayPause).is_some())
            .unwrap_or(false);
        p.fill_circle(
            rect.0 + rect.2 / 2.0,
            rect.1 + rect.3 / 2.0,
            rect.2 / 2.0,
            if active { rgba(pal.accent) } else { dimmed(pal.accent) },
        );
        let tint = if active { rgba(pal.on_accent) } else { dimmed(pal.on_accent) };
        p.glyph(middle, rect.0 + rect.2 / 2.0, rect.1 + rect.3 / 2.0, 22.0, tint);
    }
    draw_transport_button(p, card.as_ref(), row[0], super::MediaGlyph::Previous, DashButton::Previous, 20.0);
    draw_transport_button(p, card.as_ref(), row[2], super::MediaGlyph::Next, DashButton::Next, 20.0);
    // The slider: real progress from position/length.
    let value = progress_of(model);
    let groove = plan.slider.as_ref().map(|s| s.groove).unwrap_or((CONTROLS_X + (CONTROLS_W - SLIDER_W) / 2.0, 228.0, SLIDER_W, 4.0));
    p.fill_rounded(groove.0, groove.1, groove.2, groove.3, 2.0, rgba(pal.track));
    if value > 0.0 {
        p.fill_rounded(groove.0, groove.1, (groove.2 * value).max(4.0), groove.3, 2.0, rgba(pal.accent));
    }
    p.fill_rounded(groove.0 + groove.2 * value - 2.0, groove.1 - 7.0, 4.0, 18.0, 2.0, rgba(pal.accent));
    let elapsed = player.and_then(|player| player.position_micros);
    let total = player.and_then(|player| player.track.length_micros);
    p.text(&fmt_time(elapsed), groove.0, 246.0, sans13, rgba(pal.muted));
    let total_text = fmt_time(total);
    p.right(&total_text, groove.0 + groove.2, 246.0, sans13, rgba(pal.muted));
    // The player chip: the displayed player's identity.
    let chip_text = player.map_or_else(
        || "No player".to_string(),
        |player| player.identity.clone(),
    );
    let chip_w = 12.0 + 14.0 + 6.0 + p.engine.measure(&chip_text, sans13, p.s) / p.s + 12.0;
    let chip_x = CONTROLS_X + (CONTROLS_W - chip_w) / 2.0;
    p.fill_rounded(chip_x, 268.0, chip_w, 26.0, 14.0, rgba(pal.card));
    p.fill_rounded(chip_x + 12.0, 274.5, 9.0, 13.0, 2.5, rgba(pal.accent));
    p.fill_rounded(chip_x + 14.0, 276.5, 5.0, 5.0, 1.0, rgba(pal.card));
    p.text(&chip_text, chip_x + 32.0, 273.0, sans13, rgba(pal.ink));
    // The signature column: the seal and the playback state.
    draw_seal(p, 656.0, 155.0, 100.0);
    let status = if playing { "now playing" } else { "quiet" };
    p.centered(status, 656.0, 100.0, 273.0, sans14, rgba(pal.muted));
}

// -------------------------------------------------------------- performance

/// The performance page: the machine's own live dials as the reference
/// image draws them (S13) — three circular dials, the CPU one larger,
/// each a bottom arc (temperature / memory fraction in accent over the
/// track) and a top arc (usage in ink over the pale track), both with
/// the reference's rounded-cap end dots and the 10° gap between them.
/// The big figure + caption sit centered; the secondary figure + caption
/// ride the dial's right edge below the mid. Every figure comes from the
/// sampler's latest snapshot ([`BarModel::system`]); whatever the
/// machine does not expose draws the "—" no-data dash, never an invented
/// 0%.
fn draw_performance_tab(p: &mut Page, config: &BarConfig, model: &BarModel) {
    let pal = p.palette;
    let st = model.system;
    let dials = [
        (
            dial_layouts()[0],
            1.0,
            st.and_then(|s| s.gpu_temp).map(|t| (t / TEMP_ARC_MAX_C).clamp(0.0, 1.0)),
            st.and_then(|s| s.gpu_load),
            dash_or(st.and_then(|s| s.gpu_temp), &fmt_temp),
            "GPU temp",
            dash_or(st.and_then(|s| s.gpu_load), &|v| format!("{v:.0}%")),
            "Usage",
        ),
        (
            dial_layouts()[1],
            DIAL_PRIMARY_MULT,
            st.and_then(|s| s.cpu_temp).map(|t| (t / TEMP_ARC_MAX_C).clamp(0.0, 1.0)),
            st.and_then(|s| s.cpu_load),
            dash_or(st.and_then(|s| s.cpu_temp), &fmt_temp),
            "CPU temp",
            dash_or(st.and_then(|s| s.cpu_load), &|v| format!("{v:.0}%")),
            "Usage",
        ),
        (
            dial_layouts()[2],
            1.0,
            st.and_then(|s| s.memory_fraction),
            st.and_then(|s| s.disk_fraction),
            dash_or(st.and_then(|s| s.memory_used_gib), &fmt_mem),
            "Memory",
            dash_or(st.and_then(|s| s.disk_used_gib), &fmt_storage),
            "Storage",
        ),
    ];
    for ((x, y, size), primary, value1, value2, big, caption, side, side_caption) in dials {
        let stroke = DIAL_STROKE * primary;
        let r = (size - stroke) / 2.0;
        let (cx, cy) = (x + size / 2.0, y + size / 2.0);
        // The bottom arc: the temperature/fraction track and its accent
        // progress; the stroke's round caps draw both end dots.
        p.stroke_arc(cx, cy, r, ARC1_START, ARC1_END, stroke, rgba(pal.track));
        if let Some(v1) = value1 {
            if v1 > 0.003 {
                p.stroke_arc(
                    cx,
                    cy,
                    r,
                    ARC1_START,
                    ARC1_START + (ARC1_END - ARC1_START) * v1,
                    stroke,
                    rgba(pal.accent),
                );
            }
        }
        // The top arc: the usage track and its ink progress.
        p.stroke_arc(cx, cy, r, ARC2_START, ARC2_END, stroke, rgba(pal.faint));
        if let Some(v2) = value2 {
            if v2 > 0.003 {
                p.stroke_arc(
                    cx,
                    cy,
                    r,
                    ARC2_START,
                    ARC2_START + (ARC2_END - ARC2_START) * v2,
                    stroke,
                    rgba(pal.ink),
                );
            }
        }
        // The center column: the big figure over its caption, block-
        // centered like the reference's Column.
        let big_size = DIAL_BIG * primary;
        let cap_size = DIAL_CAPTION * primary;
        let side_size = DIAL_SIDE * primary;
        let block = line_height(big_size) + line_height(cap_size);
        let top = cy - block / 2.0;
        p.centered(&big, x, size, top, sans_spec(config, big_size), rgba(pal.ink));
        p.centered(caption, x, size, top + line_height(big_size), sans_spec(config, cap_size), rgba(pal.muted));
        // The side column rides the dial's right edge, from just below
        // the mid (upstream: thickness/2 + spacing.small down), both
        // lines at the same size.
        let side_y = cy + stroke / 2.0 + 6.3;
        p.centered(&side, x + size - 35.0, 70.0, side_y, sans_spec(config, side_size), rgba(pal.ink));
        p.centered(
            side_caption,
            x + size - 35.0,
            70.0,
            side_y + line_height(side_size),
            sans_spec(config, side_size),
            rgba(pal.muted),
        );
    }
}

// ----------------------------------------------------------------- glyphs

/// The 16px hand-drawn glyphs the cards use.
#[derive(Clone, Copy)]
enum Glyph16 {
    Ring,
    Multitask,
    Alarm,
    /// A small pennant — the distro row's stand-in (the theme-lookup
    /// alternative would make pixels depend on the icon theme).
    Flag,
}

fn draw_glyph16(p: &mut Page, glyph: Glyph16, cx: f32, cy: f32, color: [u8; 4]) {
    match glyph {
        Glyph16::Ring => p.stroke_arc(cx, cy, 6.0, 0.0, 360.0, 1.6, color),
        Glyph16::Multitask => {
            p.stroke_polyline(
                &[(cx - 5.0, cy - 5.0), (cx + 1.0, cy - 5.0), (cx + 1.0, cy + 1.0), (cx - 5.0, cy + 1.0), (cx - 5.0, cy - 5.0)],
                1.4,
                color,
            );
            p.stroke_polyline(
                &[(cx - 1.0, cy - 6.5), (cx + 5.0, cy - 6.5), (cx + 5.0, cy - 0.5), (cx + 3.0, cy - 0.5)],
                1.4,
                color,
            );
        }
        Glyph16::Alarm => {
            p.stroke_arc(cx, cy, 6.0, 0.0, 360.0, 1.6, color);
            p.stroke_polyline(&[(cx, cy), (cx, cy - 3.6)], 1.6, color);
            p.stroke_polyline(&[(cx, cy), (cx + 3.2, cy + 1.6)], 1.6, color);
        }
        Glyph16::Flag => {
            p.stroke_polyline(&[(cx - 4.5, cy - 6.5), (cx - 4.5, cy + 6.5)], 1.6, color);
            p.stroke_polyline(
                &[
                    (cx - 4.5, cy - 6.0),
                    (cx + 5.5, cy - 3.5),
                    (cx - 4.5, cy - 1.0),
                ],
                1.6,
                color,
            );
        }
    }
}

/// The resource card's three icon kinds.
#[derive(Clone, Copy)]
enum ResourceGlyph {
    Cpu,
    Memory,
    Disk,
}

// =========================================================================
// Tests: pixel and geometry proofs against the pinned reference layout.
// The implementations above start as stubs so the RED run shows the
// intended failures, not compile noise.
// =========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioState, DeviceState};
    use crate::desktop::profile;
    use crate::desktop::{drawer::DrawerState, DesktopConfig};
    use crate::media::{PlayerState, TrackMeta};
    use crate::render::UserInfo;

    const PAGE_W: f32 = 800.0;
    const PAGE_H: f32 = 446.0;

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

    fn player(identity: &str, status: PlaybackStatus) -> PlayerState {
        PlayerState {
            identity: identity.into(),
            bus_name: format!("org.mpris.MediaPlayer2.{identity}"),
            owner: ":1.2".into(),
            status,
            track: TrackMeta {
                title: "Ink".into(),
                artists: vec!["Kitaro".into()],
                album: "Silk Road".into(),
                art_url: String::new(),
                length_micros: Some(180_000_000),
                track_id: None,
            },
            position_micros: Some(90_000_000),
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
    can_seek: false,
        }
    }

    /// Clock, calendar, a playing track — everything the Dashboard tab
    /// can show from real state at once.
    fn full_model() -> BarModel {
        BarModel {
            system: None,
            weather: None,
            user: UserInfo::default(),
            avatar: None,
            bongo: None,
            bongo_frame: 0,
            workspaces: Vec::new(),
            focused_app: String::new(),
            focused_app_title: String::new(),
            focused_app_icon: None,
            today: Some((2026, 12, 4)), // a Friday, the reference's own test date
            notif_unseen: 0,
            notif_center: None,
            time_text: "10:30".into(),
            date_text: "vie 4 dic".into(),
            popup_open: false,
            brightness: 100.0,
            hover_hora: false,
            hover_button: None,
            tray: Vec::new(),
            audio: audio(),
            media: vec![player("mpd", PlaybackStatus::Playing)],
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
        model
    }

    fn card<'a>(layout: &'a DashLayout, name: &str) -> &'a DashCard {
        layout
            .cards
            .iter()
            .find(|card| card.name == name)
            .unwrap_or_else(|| panic!("no dashboard card {name}"))
    }

    fn px(pixmap: &tiny_skia::Pixmap, x: i32, y: i32) -> [u8; 4] {
        let c = pixmap.pixel(x as u32, y as u32).expect("in bounds").demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    fn count_where(rect: Rect, pixmap: &tiny_skia::Pixmap, pred: impl Fn([u8; 4]) -> bool) -> usize {
        let (x0, y0, w, h) = (rect.0 as u32, rect.1 as u32, rect.2 as u32, rect.3 as u32);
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

    fn is_dark(p: [u8; 4]) -> bool {
        p[3] > 0 && p[0] < 90 && p[1] < 90 && p[2] < 90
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
            .map(rgba)
            .unwrap_or_else(|| panic!("the {name} token"))
    }

    /// Counts pixels satisfying `pred` inside the annulus sector around
    /// (cx, cy): radii r0..r1, canvas degrees a0..a1 (y down, clockwise
    /// from +x, like the reference's own arc math).
    #[allow(clippy::too_many_arguments)]
    fn count_ring(
        rect: Rect,
        pixmap: &tiny_skia::Pixmap,
        cx: f32,
        cy: f32,
        r0: f32,
        r1: f32,
        a0: f32,
        a1: f32,
        pred: impl Fn([u8; 4]) -> bool,
    ) -> usize {
        let (x0, y0, w, h) = (rect.0 as u32, rect.1 as u32, rect.2 as u32, rect.3 as u32);
        let mut count = 0;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let Some(p) = pixmap.pixel(x, y) else { continue };
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let distance = dx.hypot(dy);
                if distance < r0 || distance > r1 {
                    continue;
                }
                let angle = dy.atan2(dx).to_degrees().rem_euclid(360.0);
                let c = p.demultiply();
                if angle >= a0 && angle <= a1 && pred([c.red(), c.green(), c.blue(), c.alpha()]) {
                    count += 1;
                }
            }
        }
        count
    }

    /// One dial's ring geometry off its layout: (cx, cy, inner radius,
    /// outer radius) with the stroke's own thickness and AA slack.
    fn dial_ring(layout: (f32, f32, f32)) -> (f32, f32, f32, f32) {
        let stroke = if layout.2 > DIAL_SIZE {
            DIAL_STROKE * DIAL_PRIMARY_MULT
        } else {
            DIAL_STROKE
        };
        let r = (layout.2 - stroke) / 2.0;
        (
            layout.0 + layout.2 / 2.0,
            layout.1 + layout.2 / 2.0,
            r - stroke / 2.0 - 2.0,
            r + stroke / 2.0 + 2.0,
        )
    }

    /// A realistic full sample (the live probe's own shape, pinned
    /// numbers so the fraction sectors compute exactly).
    fn live_sample() -> crate::stats::SystemStats {
        crate::stats::SystemStats {
            cpu_load: Some(0.42),
            cpu_temp: Some(55.0),
            gpu_temp: Some(61.0),
            gpu_load: Some(0.75),
            memory_used_gib: Some(9.25),
            memory_fraction: Some(0.58),
            disk_fraction: Some(0.4),
            disk_used_gib: Some(230.4),
        }
    }

    /// Paints one tab page-local at scale 1 (the full Dashboard box).
    fn paint_page(
        model: &BarModel,
        config: &BarConfig,
        tab: DashTab,
    ) -> (tiny_skia::Pixmap, DashLayout) {
        let (w, h) = tab.size();
        let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32).expect("page canvas");
        let mut engine = TextEngine::new();
        let layout = paint_dashboard(
            &mut pixmap,
            &mut engine,
            model,
            config,
            tab,
            DashHole::full(w, h),
            1.0,
        );
        (pixmap, layout)
    }

    // -----------------------------------------------------------------
    // Header
    // -----------------------------------------------------------------

    #[test]
    fn tabs_match_the_pinned_header_cells() {
        let config = config();
        let layout = layout_dashboard(&config, &quiet_model(), DashTab::Dashboard);
        // Three 256x40 cells at y 8, the header's `padding_top(BORDER+2)`:
        // the reference's three tabs, contiguous across the inner width.
        let expected_x = [16.0, 16.0 + 256.0, 16.0 + 512.0];
        for (index, tab) in DashTab::ALL.iter().enumerate() {
            let hit = layout
                .hit_at(expected_x[index] + 10.0, 20.0)
                .expect("every tab cell hits");
            assert_eq!(hit.target, DashTarget::Tab(*tab));
            assert_eq!(hit.rect, (expected_x[index], 8.0, 256.0, 40.0));
        }
        // The cells are contiguous across the inner width (no gaps), and
        // nothing outside the header hits.
        assert_eq!(layout.hit_at(271.5, 20.0).unwrap().target, DashTarget::Tab(DashTab::Dashboard));
        assert_eq!(layout.hit_at(272.5, 20.0).unwrap().target, DashTarget::Tab(DashTab::Media));
        assert_eq!(layout.hit_at(527.5, 20.0).unwrap().target, DashTarget::Tab(DashTab::Media));
        assert_eq!(layout.hit_at(528.5, 20.0).unwrap().target, DashTarget::Tab(DashTab::Performance));
        assert!(layout.hit_at(5.0, 20.0).is_none());
        assert!(layout.hit_at(400.0, 60.0).is_none());
    }

    #[test]
    fn paint_marks_the_active_tab_under_the_stacked_header() {
        let config = config();
        let model = quiet_model();
        let (pixmap, _) = paint_page(&model, &config, DashTab::Media);
        let accent = rgba(config.theme.accent);
        let ink = rgba(config.theme.fg);
        let divider = token(&config, "divider");
        // The reference's stacked header: icon above label, both centered
        // per cell. The active (Media) cell tints BOTH rows accent.
        let icon = count_near((272.0, 6.0, 256.0, 24.0), &pixmap, accent, 40);
        assert!(icon > 8, "active tab's icon paints tinted, got {icon}");
        let label = count_near((272.0, 28.0, 256.0, 24.0), &pixmap, accent, 40);
        assert!(label > 30, "active label paints tinted below the icon, got {label}");
        // The inactive (Dashboard) cell paints both rows in plain ink.
        let idle_icon = count_near((16.0, 6.0, 256.0, 24.0), &pixmap, ink, 40);
        assert!(idle_icon > 8, "inactive icon paints ink, got {idle_icon}");
        let idle_label = count_near((16.0, 28.0, 256.0, 24.0), &pixmap, ink, 40);
        assert!(idle_label > 30, "inactive label paints ink, got {idle_label}");
        // The stacked content hugs the cell's center: nothing in the
        // left quarter of the active cell.
        assert_eq!(
            count_where((272.0, 6.0, 64.0, 42.0), &pixmap, |p| p == accent),
            0,
            "icon and label center on the cell"
        );
        // The 3px accent underline rides under the ACTIVE tab's label
        // only, near the header's bottom rule.
        let under = count_where((272.0, 48.0, 256.0, 7.0), &pixmap, |p| p == accent);
        assert!(under > 40, "active (Media) tab underline, got {under}");
        let idle = count_where((16.0, 48.0, 256.0, 7.0), &pixmap, |p| p == accent);
        assert_eq!(idle, 0, "inactive (Dashboard) tab has no underline");
        // The 1px divider rule crosses the inner width at y 55.
        let rule = count_where((16.0, 54.0, 768.0, 2.0), &pixmap, |p| p == divider);
        assert!(rule > 700, "header divider rule, got {rule}");
    }

    // -----------------------------------------------------------------
    // Dashboard tab: the pinned card grid
    // -----------------------------------------------------------------

    #[test]
    fn dashboard_tab_cards_match_the_f17_t12_grid() {
        let config = config();
        let layout = layout_dashboard(&config, &quiet_model(), DashTab::Dashboard);
        let expected: [(&str, Rect); 6] = [
            ("weather", (16.0, 68.0, 224.0, 104.0)),
            ("user", (253.0, 68.0, 331.0, 104.0)),
            ("clock", (16.0, 185.0, 96.0, 247.0)),
            ("calendar", (125.0, 185.0, 350.0, 247.0)),
            ("resources", (488.0, 185.0, 96.0, 247.0)),
            ("media", (597.0, 68.0, 187.0, 364.0)),
        ];
        for (name, rect) in expected {
            assert_eq!(card(&layout, name).rect, rect, "card {name}");
        }
    }

    #[test]
    fn clock_card_renders_the_model_time_and_date() {
        let config = config();
        let model = full_model();
        let (pixmap, layout) = paint_page(&model, &config, DashTab::Dashboard);
        let clock = card(&layout, "clock").rect;
        let deep = token(&config, "accent_deep");
        // The stacked HH over MM digits draw in ACCENT_DEEP.
        let digits = count_where((clock.0 + 8.0, clock.1 + 40.0, 80.0, 140.0), &pixmap, |p| p == deep);
        assert!(digits > 60, "accent-deep stacked digits, got {digits}");
        // The three separator dots are accent discs.
        let accent = rgba(config.theme.accent);
        let dots = count_where((clock.0 + 20.0, clock.1 + 100.0, 56.0, 20.0), &pixmap, |p| p == accent);
        assert!(dots >= 3, "three accent separator dots, got {dots}");
        // The date line follows the model's own text.
        let muted = rgba(config.theme.muted);
        let date = count_near((clock.0 + 4.0, clock.1 + 150.0, 88.0, 60.0), &pixmap, muted, 40);
        assert!(date > 30, "date line under the digits, got {date}");
    }

    #[test]
    fn calendar_marks_today_on_the_monday_grid() {
        let config = config();
        let model = full_model(); // today = Fri 4 Dec 2026
        let (pixmap, layout) = paint_page(&model, &config, DashTab::Dashboard);
        let cal = card(&layout, "calendar").rect;
        let accent = rgba(config.theme.accent);
        // The reference grid: December 2026 starts on Tuesday, so the
        // first row is Mon 30 Nov ... Fri 4 Dec. Header cells at x
        // 137 + col * 44.857..., body rows at a 31 pitch below.
        let cell_cx = |col: f32| cal.0 + 12.0 + (col + 0.5) * ((cal.2 - 24.0) / 7.0);
        let row0_cy = cal.1 + (247.0 - (29.0 + 6.0 * 31.0)) / 2.0 + 29.0 + 15.5;
        // Today's disc: accent inside the disc but clear of the centered
        // digit (the reference centers the day text on the disc).
        assert_eq!(
            px(&pixmap, (cell_cx(4.0) - 11.0) as i32, row0_cy as i32),
            accent,
            "today's accent disc"
        );
        // A plain in-month cell (Mon 7 Dec, row 1 col 0) has no disc.
        let plain = px(&pixmap, cell_cx(0.0) as i32, (row0_cy + 31.0) as i32);
        assert_ne!(plain, accent, "a plain day draws no disc");
        // Weekday headers draw ink.
        let ink = rgba(config.theme.fg);
        let headers = count_near((cal.0 + 12.0, cal.1 + 24.0, cal.2 - 24.0, 10.0), &pixmap, ink, 40);
        assert!(headers > 30, "Mon..Sun header labels, got {headers}");

        // No `today` in the model: the grid body stays empty (no month
        // is invented) and no accent disc draws anywhere in the card.
        let mut model = full_model();
        model.today = None;
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        let bare = count_where(cal, &pixmap, |p| p == accent);
        assert_eq!(bare, 0, "no month, no disc");
    }

    // -----------------------------------------------------------------
    // Media: the exact player, real progress, and the resume contract
    // -----------------------------------------------------------------

    #[test]
    fn media_card_binds_transport_to_the_displayed_player() {
        let config = config();
        let model = full_model(); // mpd playing, all capabilities
        let layout = layout_dashboard(&config, &model, DashTab::Dashboard);
        let mut transport: Vec<&DashItem> = layout
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.target,
                    DashTarget::Previous { .. }
                        | DashTarget::PlayPause { .. }
                        | DashTarget::Next { .. }
                )
            })
            .collect();
        transport.sort_by_key(|item| item.rect.0 as i32);
        assert_eq!(transport.len(), 3, "prev, play/pause, next");
        let expected = [
            DashTarget::Previous { identity: "mpd".into(), owner: ":1.2".into() },
            DashTarget::PlayPause { identity: "mpd".into(), owner: ":1.2".into() },
            DashTarget::Next { identity: "mpd".into(), owner: ":1.2".into() },
        ];
        for (item, target) in transport.iter().zip(expected) {
            assert_eq!(item.target, target);
        }
        // The playing player shows the PAUSE glyph: playing pauses.
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        let play = transport[1].rect;
        let ink = rgba(config.theme.fg);
        let glyph = count_where(play, &pixmap, |p| p == ink);
        assert!(glyph > 10, "transport glyph ink inside the button, got {glyph}");

        // A paused player flips the same button to the play glyph.
        let mut paused = full_model();
        paused.media[0].status = PlaybackStatus::Paused;
        let (pixmap2, _) = paint_page(&paused, &config, DashTab::Dashboard);
        assert_ne!(
            count_where(play, &pixmap2, |p| p == ink),
            glyph,
            "the glyph follows the model's status"
        );
    }

    #[test]
    fn paused_player_resumes_from_the_dashboard_not_from_the_rail() {
        // The dashboard completes the rail's pause-only contract: a
        // paused player with CanPlay RESUMES here.
        let paused = player("mpd", PlaybackStatus::Paused);
        assert_eq!(
            transport_press(&paused, DashButton::PlayPause),
            Some(crate::media::MediaCommand::Play {
                identity: "mpd".into(),
                owner: ":1.2".into()
            }),
            "resume lands with the dashboard media tab"
        );
        // A playing player pauses (CanPause), exactly like the rail.
        let playing = player("mpd", PlaybackStatus::Playing);
        assert_eq!(
            transport_press(&playing, DashButton::PlayPause),
            Some(crate::media::MediaCommand::Pause {
                identity: "mpd".into(),
                owner: ":1.2".into()
            })
        );
        // Capability gaps stay inert: no CanPlay, no resume.
        let mut stuck = paused.clone();
        stuck.can_play = false;
        assert_eq!(transport_press(&stuck, DashButton::PlayPause), None);
        // Previous/Next ride their own capabilities.
        let mut no_skip = playing.clone();
        no_skip.can_go_next = false;
        no_skip.can_go_previous = false;
        assert_eq!(transport_press(&no_skip, DashButton::Next), None);
        assert_eq!(transport_press(&no_skip, DashButton::Previous), None);
        assert_eq!(
            transport_press(&playing, DashButton::Next),
            Some(crate::media::MediaCommand::Next {
                identity: "mpd".into(),
                owner: ":1.2".into()
            })
        );
    }
    // The rail's own pause-only press stays pinned by main.rs's tests:
    // this module only ever ADDS the resume path.

    #[test]
    fn no_player_shows_the_reference_placeholder_and_no_transport() {
        let config = config();
        let model = quiet_model();
        let layout = layout_dashboard(&config, &model, DashTab::Dashboard);
        assert!(
            !layout.items.iter().any(|item| {
                matches!(
                    item.target,
                    DashTarget::PlayPause { .. }
                        | DashTarget::Previous { .. }
                        | DashTarget::Next { .. }
                )
            }),
            "no player, no transport hits"
        );
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        // "Nothing playing" draws where the title lives — the reference's
        // own placeholder. Antialiased 16px text keeps few exact-color
        // cores, so count visible pixels instead of exact matches.
        let title = count_where((597.0, 228.0, 187.0, 24.0), &pixmap, |p| p[3] > 0);
        assert!(title > 10, "the placeholder title, got {title}");
    }

    #[test]
    fn loaded_art_paints_inside_the_disc() {
        let config = config();
        let mut model = full_model();
        let mut art = tiny_skia::Pixmap::new(64, 64).expect("art canvas");
        art.fill(tiny_skia::Color::from_rgba8(10, 200, 10, 255));
        model.media_art = Some(std::sync::Arc::new(art));

        // The Media page's 140px disc: green inside the circle…
        let (pixmap, _) = paint_page(&model, &config, DashTab::Media);
        let green = |p: [u8; 4]| p[1] > 150 && p[0] < 80 && p[2] < 80;
        let inside = count_where((127.0, 193.0, 60.0, 60.0), &pixmap, green);
        assert!(inside > 2000, "art inside the disc, got {inside}");
        // …and nothing at the square's corners (the circular clip).
        let corner = px(&pixmap, 88, 154);
        assert!(!green(corner), "the square corner is clipped, got {corner:?}");

        // The Dashboard card's 112px disc paints the same art.
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        let inside = count_where((685.0, 151.0, 50.0, 50.0), &pixmap, green);
        assert!(inside > 1500, "card art inside the disc, got {inside}");
    }

    #[test]
    fn nonsquare_art_covers_the_whole_disc_center_crop() {
        // S11 «falta que se muestre la portada en el circulo completamente»:
        // a 2:1 cover (loader shrink preserves aspect) must COVER the disc
        // — scaled by the longer side and center-cropped — never drawn
        // fit-inside with letterbox bands of card background inside the
        // circle.
        let config = config();
        let mut model = full_model();
        let mut art = tiny_skia::Pixmap::new(64, 32).expect("art canvas");
        art.fill(tiny_skia::Color::from_rgba8(10, 200, 10, 255));
        model.media_art = Some(std::sync::Arc::new(art));

        let (pixmap, _) = paint_page(&model, &config, DashTab::Media);
        let green = |p: [u8; 4]| p[1] > 120 && p[0] < 100 && p[2] < 100;
        // Near the disc's top and bottom rims — exactly where the old
        // fit-scale left card-colored letterbox bands.
        for (x, y) in [(157, 173), (157, 273), (117, 193), (197, 253)] {
            let p = px(&pixmap, x, y);
            assert!(green(p), "2:1 art must cover ({x},{y}), got {p:?}");
        }
        // …and the square's corners stay clipped off the circle.
        let corner = px(&pixmap, 92, 158);
        assert!(!green(corner), "the crop must keep the circular clip");

        // The Dashboard tab's small card shares the same rule (ref/3.png).
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        // stack = (690.5, 150); 112 disc → every sample ≥ 6px inside the rim.
        for (x, y) in [(691, 108), (691, 192), (653, 130), (729, 170)] {
            let p = px(&pixmap, x, y);
            assert!(green(p), "card art must cover ({x},{y}), got {p:?}");
        }
    }

    #[test]
    fn a_displayed_player_draws_the_spectrum_crown() {
        // S11: «fuera del circulo se muestre el "eco" de como suena» —
        // bars radiate outward from just past the cover disc, in accent,
        // with rounded caps, bounded by the ring stack.
        let config = config();
        let accent = rgba(config.theme.accent);
        let is_accent_in = |pixmap: &tiny_skia::Pixmap, x: i32, y: i32| {
            let p = px(pixmap, x, y);
            p[3] > 0
                && p[0].abs_diff(accent[0]) <= 40
                && p[1].abs_diff(accent[1]) <= 40
                && p[2].abs_diff(accent[2]) <= 40
        };

        // A live frame with two full bars: one pointing +x (i=0), one
        // straight down (i=15 of 60 → a quarter turn, y-down canvas).
        let mut model = full_model();
        let mut values = [0.0f32; crate::spectrum::SPECTRUM_BARS];
        values[0] = 1.0;
        values[15] = 1.0;
        model.spectrum = Some(values);
        let (pixmap, _) = paint_page(&model, &config, DashTab::Media);
        // The +x bar crosses (157+90, 223): between the inner 76.5 and
        // its full-length tip 127.5.
        assert!(is_accent_in(&pixmap, 247, 223), "the east bar paints, got {:?}", px(&pixmap, 247, 223));
        // The down bar crosses (157, 223+90).
        assert!(is_accent_in(&pixmap, 157, 313), "the south bar paints, got {:?}", px(&pixmap, 157, 313));
        // The crown is bounded: past the stack's max radius, nothing.
        assert!(!is_accent_in(&pixmap, 292, 223), "nothing paints past the stack, got {:?}", px(&pixmap, 292, 223));
        // Quiet heights still draw stubs (upstream's 1e-2 floor).
        let mut stubs = [0.0f32; crate::spectrum::SPECTRUM_BARS];
        stubs[0] = 0.01;
        model.spectrum = Some(stubs);
        let (pixmap, _) = paint_page(&model, &config, DashTab::Media);
        assert!(
            is_accent_in(&pixmap, 236, 223),
            "a stub still paints at the base, got {:?}",
            px(&pixmap, 236, 223)
        );
    }

    #[test]
    fn without_cava_the_crown_draws_the_static_profile() {
        // Absent or dying cava → static bars (never an empty ring, never
        // an animation): the player-only model, spectrum None, still
        // paints accent ink around the disc.
        let config = config();
        let pal = DashPalette::of(&config);
        let accent = rgba(pal.accent);
        let track = rgba(pal.track);
        let model = full_model(); // playing, no spectrum
        let (pixmap, _) = paint_page(&model, &config, DashTab::Media);
        let annulus = (87.0, 163.0, 140.0, 120.0); // bars only live outside the disc
        let ink = count_where(annulus, &pixmap, |p| {
            p[3] > 0
                && p[0].abs_diff(accent[0]) <= 40
                && p[1].abs_diff(accent[1]) <= 40
                && p[2].abs_diff(accent[2]) <= 40
        });
        assert!(ink > 100, "the static crown paints, got {ink}");

        // Nothing playing: the placeholder keeps the old track ring and
        // draws no crown.
        let quiet = quiet_model();
        let (pixmap, _) = paint_page(&quiet, &config, DashTab::Media);
        let ring = count_where((67.0, 133.0, 180.0, 180.0), &pixmap, |p| {
            p[3] > 0
                && p[0].abs_diff(track[0]) <= 40
                && p[1].abs_diff(track[1]) <= 40
                && p[2].abs_diff(track[2]) <= 40
        });
        assert!(ring > 50, "the quiet placeholder keeps its track ring, got {ring}");
    }

    #[test]
    fn the_small_card_gets_no_crown_just_a_full_cover() {
        // ref/3.png: the Dashboard tab's media card shows ONLY the cover
        // filling its disc — the bars crown belongs to the Media tab.
        let config = config();
        let model = full_model(); // playing → the old bug would ring it
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        let pal = DashPalette::of(&config);
        let accent = rgba(pal.accent);
        // Two probes past the card's progress ring (r = 63 + 1.5) where a
        // wrongly-drawn bar would cross (the static profile's stubs and
        // bumps far exceed the 1e-2 floor there).
        for (x, y) in [(762, 150), (690, 222)] {
            let p = px(&pixmap, x, y);
            let is_accent = p[3] > 0
                && p[0].abs_diff(accent[0]) <= 40
                && p[1].abs_diff(accent[1]) <= 40
                && p[2].abs_diff(accent[2]) <= 40;
            assert!(!is_accent, "no bars around the small card ({x},{y}), got {p:?}");
        }
    }

    /// S11 fixture (offscreen only — never a screenshot): renders the
    /// Media tab and the Dashboard tab's media card to PNGs under the
    /// temp dir so a human eye (or a pixel probe) can compare the crown
    /// and the center-cropped cover against the reference images.
    /// Run with: `cargo test -- --ignored render_s11 --nocapture`.
    #[test]
    #[ignore]
    fn render_s11_png_fixtures() {
        let config = config();
        let out = std::path::PathBuf::from(
            std::env::var("OH_SHELL_S11_OUT").unwrap_or_else(|_| std::env::temp_dir().display().to_string()),
        );
        std::fs::create_dir_all(&out).expect("fixture dir");

        // A 2:1 cover (the loader's aspect-preserving shrink shape) and
        // a square one; live-shaped heights from the static profile.
        let mut art = tiny_skia::Pixmap::new(64, 32).expect("art canvas");
        art.fill(tiny_skia::Color::from_rgba8(120, 40, 60, 255));
        for y in 0..32 {
            for x in 0..64 {
                let wave = ((x as f32 / 6.0).sin() * 60.0
                    + (y as f32 / 4.0).cos() * 50.0) as i32;
                art.pixels_mut()[y * 64 + x] = tiny_skia::PremultipliedColorU8::from_rgba(
                    (120 + wave).clamp(0, 255) as u8,
                    (40 + wave / 2).clamp(0, 255) as u8,
                    (60 + wave).clamp(0, 255) as u8,
                    255,
                )
                .expect("opaque");
            }
        }
        let mut model = full_model();
        model.media_art = Some(std::sync::Arc::new(art));
        model.spectrum = Some(*crate::spectrum::static_values());
        let (pixmap, _) = paint_page(&model, &config, DashTab::Media);
        std::fs::write(out.join("s11-media-tab.png"), pixmap.encode_png().expect("png"))
            .expect("write media tab");

        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        std::fs::write(out.join("s11-dashboard-card.png"), pixmap.encode_png().expect("png"))
            .expect("write dashboard card");

        // The placeholder: nothing playing, nothing loaded.
        let (pixmap, _) = paint_page(&quiet_model(), &config, DashTab::Media);
        std::fs::write(out.join("s11-media-tab-quiet.png"), pixmap.encode_png().expect("png"))
            .expect("write quiet");
        println!("s11 fixtures under {}", out.display());
    }

    /// S11 CPU measurement (offscreen, `#[ignore]`d): paints the Media
    /// tab with crown + 2:1 cover at scales 1 and 2, with and without the
    /// crown, and prints per-frame costs — the numbers the user's
    /// consumption check needs. Run with:
    /// `cargo test -- --ignored measure_s11_cpu --nocapture`.
    #[test]
    #[ignore]
    fn measure_s11_cpu() {
        let config = config();
        let mut art = tiny_skia::Pixmap::new(64, 32).expect("art canvas");
        art.fill(tiny_skia::Color::from_rgba8(120, 40, 60, 255));
        let mut model = full_model();
        model.media_art = Some(std::sync::Arc::new(art));
        model.spectrum = Some(*crate::spectrum::static_values());
        let mut quiet = full_model();
        quiet.spectrum = None;

        let frames = 100;
        let mut engine = TextEngine::new();
        for scale in [1.0, 2.0] {
            for (name, model) in [("crown+art", &model), ("no crown", &quiet)] {
                let started = std::time::Instant::now();
                for _ in 0..frames {
                    let (w, h) = DashTab::Media.size();
                    let mut pixmap = tiny_skia::Pixmap::new(
                        ((w * scale) as u32).max(1),
                        ((h * scale) as u32).max(1),
                    )
                    .expect("canvas");
                    paint_dashboard(
                        &mut pixmap,
                        &mut engine,
                        model,
                        &config,
                        DashTab::Media,
                        DashHole::full(w, h),
                        scale,
                    );
                }
                let per_frame = started.elapsed().as_secs_f64() * 1000.0 / frames as f64;
                // One Media tab at 30 fps: the share of one core.
                let cpu_at_30fps = per_frame * 30.0 / 1000.0 * 100.0;
                println!(
                    "scale {scale} {name}: {per_frame:.3} ms/frame → {cpu_at_30fps:.1}% of one core at 30 fps"
                );
            }
        }
    }

    #[test]
    fn seek_command_requires_capability_length_and_track_id() {
        let mut player = player("mpd", PlaybackStatus::Playing);
        player.track.length_micros = Some(180_000_000);
        player.track.track_id = Some("/org/mpris/MediaPlayer2/Track/1".into());
        player.can_seek = true;
        assert_eq!(
            seek_command(&player, 0.25),
            Some(crate::media::MediaCommand::SetPosition {
                identity: "mpd".into(),
                owner: ":1.2".into(),
                track_id: "/org/mpris/MediaPlayer2/Track/1".into(),
                position_micros: 45_000_000,
            })
        );
        // Clamped at both ends.
        assert_eq!(
            seek_command(&player, 2.0),
            Some(crate::media::MediaCommand::SetPosition {
                identity: "mpd".into(),
                owner: ":1.2".into(),
                track_id: "/org/mpris/MediaPlayer2/Track/1".into(),
                position_micros: 180_000_000,
            })
        );
        // Missing pieces are inert presses, never invented seeks.
        let mut no_seek = player.clone();
        no_seek.can_seek = false;
        assert_eq!(seek_command(&no_seek, 0.5), None);
        let mut no_length = player.clone();
        no_length.track.length_micros = None;
        assert_eq!(seek_command(&no_length, 0.5), None);
        let mut no_track = player;
        no_track.track.track_id = None;
        assert_eq!(seek_command(&no_track, 0.5), None);
    }

    #[test]
    fn media_tab_slider_reads_real_progress() {
        let config = config();
        let model = full_model(); // 90s of 180s
        let layout = layout_dashboard(&config, &model, DashTab::Media);
        let slider = layout.slider.as_ref().expect("the media tab slider");
        let mid = slider.groove.0 + slider.groove.2 / 2.0;
        let value = layout.slider_value_at(mid).expect("value at the groove");
        assert!((value - 0.5).abs() < 0.01, "90s of 180s = 0.5, got {value}");
        // Clamped past both ends.
        assert_eq!(layout.slider_value_at(slider.groove.0 - 50.0), Some(0.0));
        assert_eq!(layout.slider_value_at(slider.groove.0 + 400.0), Some(1.0));

        // The fill paints up to the value and not beyond.
        let (pixmap, painted) = paint_page(&model, &config, DashTab::Media);
        let painted_slider = painted.slider.as_ref().expect("slider in the painted layout");
        let accent = rgba(config.theme.accent);
        let track = token(&config, "track");
        let (gx, gy, gw) = (painted_slider.groove.0, painted_slider.groove.1, painted_slider.groove.2);
        let filled = count_where((gx, gy - 2.0, gw * 0.5 - 2.0, 8.0), &pixmap, |p| p == accent);
        assert!(filled > 20, "fill up to the value, got {filled}");
        let past = count_where((gx + gw * 0.5 + 3.0, gy - 2.0, gw * 0.5 - 6.0, 8.0), &pixmap, |p| p == accent);
        assert_eq!(past, 0, "no fill past the value");
        let groove = count_where((gx, gy - 2.0, gw, 8.0), &pixmap, |p| p == track);
        assert!(groove > 100, "the track spans the whole groove, got {groove}");

        // Length + position format the pinned m:ss pair.
        assert_eq!(fmt_time(Some(90_000_000)), "1:30");
        assert_eq!(fmt_time(Some(180_000_000)), "3:00");
        assert_eq!(fmt_time(None), "--:--");
    }

    #[test]
    fn media_tab_status_text_follows_playback() {
        let config = config();
        let mut model = full_model();
        let (playing, _) = paint_page(&model, &config, DashTab::Media);
        model.media[0].status = PlaybackStatus::Paused;
        let (paused, _) = paint_page(&model, &config, DashTab::Media);
        // "now playing" vs "quiet" — different pixels in the status band.
        let band = (620.0, 268.0, 140.0, 22.0);
        let diff = count_where(band, &playing, |p| p[3] > 0) as isize
            - count_where(band, &paused, |p| p[3] > 0) as isize;
        assert!(diff.abs() > 6, "the status text flips with the model, diff {diff}");
        // The player chip names the displayed player either way.
        let chip = count_where((312.0, 240.0, 236.0, 40.0), &playing, is_dark);
        assert!(chip > 20, "the player chip draws its identity, got {chip}");
    }

    // -----------------------------------------------------------------
    // The drawer hole: planned spans, clipping, scale
    // -----------------------------------------------------------------

    #[test]
    fn hole_follows_the_planned_spans() {
        let doc = profile::document().expect("the Ink preset parses");
        let desktop = DesktopConfig { enabled: true, ..doc.desktop.clone() };
        let sizes = drawer::DrawerSizes::reference();
        let mut state = DrawerState::new(desktop.motion.clone());
        assert_eq!(dashboard_hole(&drawer::frame_spans(&desktop, (1920, 1080), &sizes, &state).unwrap()), None);
        state.open_direct(drawer::Drawer::Dashboard, std::time::Duration::from_millis(0));
        state.tick(std::time::Duration::from_millis(1_000));
        let hole = dashboard_hole(
            &drawer::frame_spans(&desktop, (1920, 1080), &sizes, &state).unwrap(),
        )
        .expect("an open dashboard plans a hole");
        // Centered on the frame mid: (1920 + 60 - 6) / 2 = 987.
        assert_eq!(hole.from, 587.0);
        assert_eq!(hole.to, 1387.0);
        assert_eq!(hole.depth, 446.0);
    }

    #[test]
    fn paint_stays_inside_the_shown_hole() {
        let config = config();
        let model = full_model();
        let mut pixmap = tiny_skia::Pixmap::new(1000, 456).expect("strip canvas");
        let mut engine = TextEngine::new();
        let layout = paint_dashboard(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            DashTab::Dashboard,
            DashHole { from: 100.0, to: 900.0, depth: 200.0 },
            1.0,
        );
        // The painted layout is pixmap-local: the header sits at the
        // hole's origin.
        let tab = layout.hit_at(100.0 + 26.0, 20.0).expect("the first tab moved with the hole");
        assert_eq!(tab.rect.0, 100.0 + 16.0);
        // Content paints inside the box…
        assert!(count_where((100.0, 8.0, 800.0, 48.0), &pixmap, |p| p[3] > 0) > 100);
        // …and nothing lands past the shown depth, past the box sides,
        // or in the rounded inner corners' shadow.
        assert_eq!(count_where((0.0, 201.0, 1000.0, 255.0), &pixmap, |p| p[3] > 0), 0, "below the depth");
        assert_eq!(count_where((0.0, 0.0, 100.0, 456.0), &pixmap, |p| p[3] > 0), 0, "west of the box");
        assert_eq!(count_where((900.0, 0.0, 100.0, 456.0), &pixmap, |p| p[3] > 0), 0, "east of the box");
        assert_eq!(px(&pixmap, 102, 198)[3], 0, "the inner corner arc carves the body");
    }

    #[test]
    fn a_clamped_hole_never_paints_past_the_screen_edge() {
        let config = config();
        let model = quiet_model();
        let mut pixmap = tiny_skia::Pixmap::new(1200, 446).expect("small strip");
        let mut engine = TextEngine::new();
        paint_dashboard(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            DashTab::Dashboard,
            DashHole { from: 300.0, to: 900.0, depth: 446.0 },
            1.0,
        );
        // The 800px page clips at the hole's right wall: the divider rule
        // stops there and nothing paints beyond it.
        assert_eq!(count_where((901.0, 0.0, 299.0, 446.0), &pixmap, |p| p[3] > 0), 0);
        assert!(count_where((700.0, 54.0, 199.0, 2.0), &pixmap, |p| p[3] > 0) > 0, "the rule rides to the wall");
    }

    #[test]
    fn shorter_pages_hang_inside_the_pinned_box() {
        // The shell's hole keeps the Dashboard tab's 446px box; the media
        // page (392px) hangs from the screen edge inside it, its content
        // intact and nothing painted below the page's own body.
        let config = config();
        let model = full_model();
        let mut pixmap = tiny_skia::Pixmap::new(800, 446).expect("pinned box");
        let mut engine = TextEngine::new();
        let layout = paint_dashboard(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            DashTab::Media,
            DashHole::full(PAGE_W, PAGE_H),
            1.0,
        );
        // The transport rides at its page position, bindable as always.
        let play = layout
            .items
            .iter()
            .find(|item| matches!(item.target, DashTarget::PlayPause { .. }))
            .expect("the media page transport inside the pinned box");
        assert_eq!(play.rect, (407.0, 174.0, 46.0, 46.0));
        let ink = rgba(config.theme.fg);
        assert!(count_where((407.0, 174.0, 46.0, 46.0), &pixmap, |p| p[3] > 0) > 50);
        // The ring stack paints (track ring + art disc), its title draws ink.
        assert!(count_where((32.0, 98.0, 250.0, 250.0), &pixmap, |p| p[3] > 0) > 500, "ring art area");
        assert!(count_near((312.0, 98.0, 236.0, 20.0), &pixmap, ink, 40) > 20, "page title");
        // The page's own body ends at 392 (68 + 310): the box's tail is
        // paper for the frame's strip, never page content.
        assert_eq!(count_where((0.0, 379.0, 800.0, 67.0), &pixmap, |p| p[3] > 0), 0);
    }

    #[test]
    fn the_performance_tab_layouts_the_reference_dials() {
        // S13: the reference's dial row at the shell's ×0.9 scale — GPU
        // and Memory 180 squares, the CPU dial 216 (primary ×1.2), all
        // centered on the body's mid, the row filling the inner width.
        let [gpu, cpu, memory] = dial_layouts();
        let close = |a: f32, b: f32| (a - b).abs() < 0.01;
        for (layout, expected, label) in [
            (gpu, (43.0, 124.0, 180.0), "GPU"),
            (cpu, (285.25, 106.0, 216.0), "CPU"),
            (memory, (563.5, 124.0, 180.0), "Memory"),
        ] {
            assert!(
                close(layout.0, expected.0) && close(layout.1, expected.1) && close(layout.2, expected.2),
                "the {label} dial at {layout:?}, expected {expected:?}"
            );
        }
        let mid = BODY_TOP + PERF_BODY.1 / 2.0;
        for &(x, y, size) in dial_layouts().iter() {
            assert!(
                (y + size / 2.0 - mid).abs() < 0.01,
                "every dial centers on the body's mid (x {x})"
            );
        }
        // The row fills the inner width: 16 + 27 + 180 + gap + 216 + gap
        // + 180 + 40.5 = 784 = PAD + 768.
        assert!((memory.0 + memory.2 + 40.5 - (PAD + PERF_BODY.0)).abs() < 0.01);
        // The planned cards carry the same boxes.
        let config = config();
        let layout = layout_dashboard(&config, &full_model(), DashTab::Performance);
        assert_eq!(card(&layout, "gpu").rect, (gpu.0, gpu.1, gpu.2, gpu.2));
        assert_eq!(card(&layout, "cpu").rect, (cpu.0, cpu.1, cpu.2, cpu.2));
        assert_eq!(card(&layout, "memory").rect, (memory.0, memory.1, memory.2, memory.2));
        // The page box stays the drawer's pinned Performance size.
        assert_eq!(DashTab::Performance.size(), (800.0, 360.0));
        // The header cells stay pinned (three tabs across the inner width).
        let first = layout.hit_at(26.0, 20.0).expect("the Dashboard cell hits");
        assert_eq!(first.rect, (16.0, 8.0, 256.0, 40.0));
        let third = layout
            .hit_at(16.0 + 512.0 + 10.0, 20.0)
            .expect("the Performance cell hits");
        assert_eq!(third.target, DashTarget::Tab(DashTab::Performance));
    }

    #[test]
    fn the_performance_tab_paints_the_live_samples() {
        // S13: real machine figures draw as the reference's two-arc
        // dials — the bottom arc carries the temperature/fraction in
        // accent over the track, the top arc carries the usage fraction
        // in ink over the pale track, the center column shows the big
        // figure over its caption, and the side figures sit at the right
        // edge below the mid.
        let config = config();
        let mut model = full_model();
        model.system = Some(live_sample());
        let (pixmap, _) = paint_page(&model, &config, DashTab::Performance);
        let ink = rgba(config.theme.fg);
        let accent = rgba(config.theme.accent);
        let muted = rgba(config.theme.muted);
        let track = token(&config, "track");
        let faint = token(&config, "faint");
        // Per-dial sectors: the bottom fractions end at 163.6°/151.9°/
        // 146.5°, so 200..218 is bare track on all three; the top
        // fractions end at 327.5°/284.6°/282°, so all cover 245..255 and
        // the GPU's bare track starts at 332.
        let [gpu, cpu, memory] = dial_layouts();
        for (layout, top_track_sector, label) in [
            (gpu, (332.0, 342.0), "GPU"),
            (cpu, (300.0, 310.0), "CPU"),
            (memory, (300.0, 310.0), "Memory"),
        ] {
            let (cx, cy, r0, r1) = dial_ring(layout);
            let rect = (layout.0, layout.1, layout.2, layout.2);
            // The bottom arc: accent fraction over the track…
            let bottom = count_ring(rect, &pixmap, cx, cy, r0, r1, 60.0, 120.0, |p| p == accent);
            assert!(bottom > 40, "the {label} dial's bottom fraction paints, got {bottom}");
            let bare = count_ring(rect, &pixmap, cx, cy, r0, r1, 200.0, 218.0, |p| p == track);
            assert!(bare > 5, "the {label} dial's bare bottom track shows, got {bare}");
            // …and accent never paints the top arc (it is the bottom's color).
            let top_accent = count_ring(rect, &pixmap, cx, cy, r0, r1, 230.0, 360.0, |p| p == accent);
            assert_eq!(top_accent, 0, "the {label} dial's top arc takes no accent");
            // The top arc: pale track with the usage fraction in ink.
            let progress = count_ring(rect, &pixmap, cx, cy, r0, r1, 245.0, 255.0, |p| p == ink);
            assert!(progress > 5, "the {label} dial's top fraction paints, got {progress}");
            let (ta0, ta1) = top_track_sector;
            let pale = count_ring(rect, &pixmap, cx, cy, r0, r1, ta0, ta1, |p| p == faint);
            assert!(pale > 5, "the {label} dial's pale top track shows, got {pale}");
            // The ink stops well before the arc's end cap.
            let over = count_ring(rect, &pixmap, cx, cy, r0, r1, 344.0, 356.0, |p| p == ink);
            assert_eq!(over, 0, "the {label} dial's top fraction stops early");
            // The center column: big figure over a muted caption.
            let cy_mid = layout.1 + layout.2 / 2.0;
            let big_band = (layout.0, cy_mid - 24.0, layout.2, 26.0);
            assert!(
                count_near(big_band, &pixmap, ink, 40) > 15,
                "the {label} dial's big figure paints"
            );
            let cap_band = (layout.0, cy_mid + 2.0, layout.2, 20.0);
            assert!(
                count_near(cap_band, &pixmap, muted, 40) > 10,
                "the {label} dial's caption paints"
            );
            // The side figure sits at the right edge below the mid.
            let side_band = (layout.0 + layout.2 - 34.0, cy_mid + 8.0, 76.0, 42.0);
            assert!(
                count_near(side_band, &pixmap, ink, 40) > 8,
                "the {label} dial's side figure paints"
            );
        }
        // The CPU dial is the primary: its big figure renders visibly
        // larger than the GPU's (30.24pt vs 25.2pt).
        let gpu_big = count_near((gpu.0, gpu.1 + 90.0 - 24.0, gpu.2, 26.0), &pixmap, ink, 40);
        let cpu_big = count_near((cpu.0, cpu.1 + 108.0 - 29.0, cpu.2, 31.0), &pixmap, ink, 40);
        assert!(
            cpu_big > gpu_big,
            "the CPU dial's figure is the larger primary, {cpu_big} vs {gpu_big}"
        );
    }

    #[test]
    fn the_performance_tab_draws_dashes_until_a_sample_lands() {
        // S8's honesty rule on the new design: no sample (the tab just
        // opened, the first tick has not landed, the machine hides a
        // sensor) draws the reference's "—" no-data dashes on bare
        // tracks — never an invented 0% or a fraction-colored arc.
        let config = config();
        let model = quiet_model(); // system: None
        assert!(model.system.is_none());
        let (pixmap, _) = paint_page(&model, &config, DashTab::Performance);
        let ink = rgba(config.theme.fg);
        let accent = rgba(config.theme.accent);
        let track = token(&config, "track");
        let faint = token(&config, "faint");
        for &(layout, label) in [
            (dial_layouts()[0], "GPU"),
            (dial_layouts()[1], "CPU"),
            (dial_layouts()[2], "Memory"),
        ]
        .iter()
        {
            let (cx, cy, r0, r1) = dial_ring(layout);
            let rect = (layout.0, layout.1, layout.2, layout.2);
            // No fractions paint: neither fg color lands on its arc.
            let bottom = count_ring(rect, &pixmap, cx, cy, r0, r1, 45.0, 220.0, |p| p == accent);
            assert!(bottom < 5, "no sample, no {label} bottom fraction, got {bottom}");
            let top = count_ring(rect, &pixmap, cx, cy, r0, r1, 230.0, 360.0, |p| p == ink);
            assert!(top < 5, "no sample, no {label} top fraction, got {top}");
            // The tracks still paint: the dials read as dials, not blanks.
            let bottom_track = count_ring(rect, &pixmap, cx, cy, r0, r1, 45.0, 220.0, |p| p == track);
            assert!(bottom_track > 100, "the {label} dial's bottom track shows");
            let top_track = count_ring(rect, &pixmap, cx, cy, r0, r1, 230.0, 360.0, |p| p == faint);
            assert!(top_track > 80, "the {label} dial's top track shows");
            // The "—" dashes paint at the center column and side column.
            let cy_mid = layout.1 + layout.2 / 2.0;
            let big_band = (layout.0, cy_mid - 24.0, layout.2, 26.0);
            assert!(count_near(big_band, &pixmap, ink, 40) > 5, "the no-data dash paints");
            let side_band = (layout.0 + layout.2 - 34.0, cy_mid + 8.0, 76.0, 42.0);
            assert!(count_near(side_band, &pixmap, ink, 40) > 3, "the side dash paints");
        }
    }

    #[test]
    fn the_dial_arcs_end_in_dots_and_keep_their_gaps() {
        // The reference's signature: both arcs end in their rounded-cap
        // dots and the 10° gap between them stays open.
        let config = config();
        let mut model = full_model();
        model.system = Some(crate::stats::SystemStats {
            cpu_load: Some(0.02),
            cpu_temp: Some(9.0),
            gpu_temp: Some(9.0),  // 0.1 of 90°C → the bottom fraction ends at 62.5°
            gpu_load: Some(0.02), // the top fraction ends at 232.6°
            memory_used_gib: Some(1.6),
            memory_fraction: Some(0.1),
            disk_fraction: Some(0.02),
            disk_used_gib: Some(2.0),
        });
        let (pixmap, _) = paint_page(&model, &config, DashTab::Performance);
        let ink = rgba(config.theme.fg);
        let accent = rgba(config.theme.accent);
        let track = token(&config, "track");
        let faint = token(&config, "faint");
        let any = |p: [u8; 4]| p[3] > 0;
        let [gpu, _, memory] = dial_layouts();
        for (layout, label) in [(gpu, "GPU"), (memory, "Memory")] {
            let (cx, cy, r0, r1) = dial_ring(layout);
            let rect = (layout.0, layout.1, layout.2, layout.2);
            // Mid-gap (224.5..225.5°, clear of both caps' reach) paints
            // nothing at all.
            let gap = count_ring(rect, &pixmap, cx, cy, r0, r1, 224.5, 225.5, any);
            assert_eq!(gap, 0, "the {label} dial's arc gap stays open, got {gap}");
            // The right gap (between the top arc's end and the bottom
            // arc's start) carries no ARC CORE paint — the side figure's
            // text is the only thing there. Alpha guards against the
            // demultiplied AA fringe (it keeps the arc's pure RGB at
            // partial coverage; only the arc's solid core counts).
            let arcs = count_ring(rect, &pixmap, cx, cy, r0, r1, 4.0, 40.0, |p| {
                p[3] > 200 && (p == track || p == accent || p == faint)
            });
            assert_eq!(arcs, 0, "the {label} dial's right gap carries no arcs, got {arcs}");
            // A 2% top fraction paints as its round start dot…
            let dot = count_ring(rect, &pixmap, cx, cy, r0, r1, 230.0, 237.0, |p| p == ink);
            assert!(dot > 3, "the {label} dial's top dot paints at the arc start, got {dot}");
            // …and nowhere along the rest of the arc.
            let rest = count_ring(rect, &pixmap, cx, cy, r0, r1, 250.0, 350.0, |p| p == ink);
            assert!(rest < 5, "the {label} dial's 2% fraction stays a dot, got {rest}");
            // The 10% bottom fraction ends in its dot at ~62.5°…
            let bottom_dot = count_ring(rect, &pixmap, cx, cy, r0, r1, 56.0, 68.0, |p| p == accent);
            assert!(
                bottom_dot > 3,
                "the {label} dial's bottom fraction reaches its dot, got {bottom_dot}"
            );
            // …leaving the rest bare track.
            let bare = count_ring(rect, &pixmap, cx, cy, r0, r1, 90.0, 210.0, |p| p == accent);
            assert!(bare < 5, "the {label} dial's bottom fraction stops at its dot, got {bare}");
        }
    }

    #[test]
    fn the_dial_figures_format_like_the_reference() {
        // Temperatures ceil (the reference's Math.ceil), not round.
        assert_eq!(fmt_temp(54.4), "55°C");
        assert_eq!(fmt_temp(54.0), "54°C");
        // Memory: one decimal with trailing zeros trimmed (+toFixed(1)).
        assert_eq!(fmt_mem(5.43), "5.4GiB");
        assert_eq!(fmt_mem(5.0), "5GiB");
        assert_eq!(fmt_mem(12.26), "12.3GiB");
        assert_eq!(fmt_mem(0.5), "512MiB");
        // Storage: the floored integer (Math.floor).
        assert_eq!(fmt_storage(230.9), "230GiB");
        assert_eq!(fmt_storage(0.5), "512MiB");
        // A missing figure is the reference's em dash on every slot.
        assert_eq!(dash_or(None as Option<f32>, &fmt_temp), "\u{2014}");
        assert_eq!(dash_or(Some(54.4), &fmt_temp), "55°C");
        assert_eq!(dash_or(None as Option<f32>, &|v| format!("{v:.0}%")), "\u{2014}");
    }

    #[test]
    fn dumps_a_png_when_the_environment_asks() {
        // Offscreen verification aid: OH_SHELL_DUMP_PERF_PNG=/tmp/x.png
        // writes the live-sample page (plus a "-empty" no-sample page)
        // for an eyeball check. No env, no write.
        let Ok(path) = std::env::var("OH_SHELL_DUMP_PERF_PNG") else {
            return;
        };
        let config = config();
        let mut model = full_model();
        model.system = Some(live_sample());
        let (pixmap, _) = paint_page(&model, &config, DashTab::Performance);
        pixmap.save_png(&path).expect("the live-sample PNG writes");
        let (pixmap, _) = paint_page(&quiet_model(), &config, DashTab::Performance);
        pixmap
            .save_png(path.replace(".png", "-empty.png"))
            .expect("the no-sample PNG writes");
    }


    #[test]
    fn scale_two_paints_device_pixels() {
        let config = config();
        let model = full_model();
        let mut pixmap = tiny_skia::Pixmap::new(1600, 892).expect("2x canvas");
        let mut engine = TextEngine::new();
        paint_dashboard(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            DashTab::Dashboard,
            DashHole::full(PAGE_W, PAGE_H),
            2.0,
        );
        // The weather card's surface at logical (50, 120) sits at (100, 240).
        assert_eq!(px(&pixmap, 100, 240), rgba(config.theme.card));
        // And its surface sits exactly at 2 * the card's interior.
        assert_eq!(px(&pixmap, 2 * 16 + 14, 2 * 68 + 14), rgba(config.theme.card));
    }

    // -----------------------------------------------------------------
    // F17 T12 (S16-S17): the rebuilt Dashboard tab (ref/4.png)
    // -----------------------------------------------------------------

    #[test]
    fn month_cells_cover_six_monday_first_weeks_with_adjacent_tails() {
        // December 2026 starts on a Tuesday: one leading day (Nov 30).
        let cells = month_cells(2026, 12);
        assert_eq!(cells.len(), 6);
        assert_eq!(cells[0][0], (30, false));
        assert_eq!(cells[0][1], (1, true));
        assert_eq!(cells[0][6], (6, true));
        assert_eq!(cells[1][0], (7, true));
        // 31 days + 1 lead → the 42-cell grid tail fills January 1..=10.
        assert_eq!(cells[5], vec![(4, false), (5, false), (6, false), (7, false), (8, false), (9, false), (10, false)]);

        // A Monday-starting 28-day February (2021): no leading days,
        // four exact weeks then a two-week March tail.
        let cells = month_cells(2021, 2);
        assert_eq!(cells[0][0], (1, true));
        assert_eq!(cells[3][6], (28, true));
        assert_eq!(cells[4][0], (1, false));
        assert_eq!(cells[5][0], (8, false));
        assert_eq!(cells[5][6], (14, false));
        // Year roll: January leads with December's tail.
        let cells = month_cells(2027, 1);
        assert_eq!(cells[0][0], (28, false));
        assert_eq!(cells[0][4], (1, true));
    }

    #[test]
    fn the_weather_card_draws_the_snapshot_and_the_honest_placeholder() {
        use crate::weather::Snapshot;
        let config = config();
        let pal = DashPalette::of(&config);

        // Loaded: 15°C + Despejado in the card's text column, the sun
        // glyph's rays in accent around (60, 118).
        let mut model = full_model();
        model.weather = Some(Snapshot { temp_c: Some(15.4), code: Some(0) });
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        let temp_zone = (102.0, 88.0, 122.0, 44.0);
        let deep = rgba(pal.accent_deep);
        let temp_ink = count_where(temp_zone, &pixmap, |p| {
            p[3] > 0 && p[0].abs_diff(deep[0]) <= 40 && p[1].abs_diff(deep[1]) <= 40 && p[2].abs_diff(deep[2]) <= 40
        });
        assert!(temp_ink > 60, "the 15°C figure draws, got {temp_ink}");
        // The card never invents: rounded 15.4 → 15 (probe the glyph's
        // left edge existence is enough above; the placeholder below
        // proves the alternative).

        // Nothing loaded: the dash placeholder replaces the figure.
        let quiet = full_model();
        let (pixmap, _) = paint_page(&quiet, &config, DashTab::Dashboard);
        let temp_ink = count_where(temp_zone, &pixmap, |p| {
            p[3] > 0 && p[0].abs_diff(deep[0]) <= 40 && p[1].abs_diff(deep[1]) <= 40 && p[2].abs_diff(deep[2]) <= 40
        });
        assert!(temp_ink > 0, "the — placeholder draws");
        // …and the unknown glyph is a dash (no sun disc in the icon box).
        let sun_zone = (44.0, 98.0, 32.0, 32.0);
        let disc = count_where(sun_zone, &pixmap, |p| p == rgba(pal.accent));
        // The placeholder's own dash has ~30 core pixels; the sun's disc
        // plus eight rays would clear 100.
        assert!(disc < 80, "no sun disc on the placeholder, got {disc}");
    }

    #[test]
    fn the_user_card_draws_the_real_rows_and_the_no_data_dash() {
        let config = config();
        let mut model = full_model();
        model.user = UserInfo {
            distro: "CachyOS Linux".into(),
            compositor: "niri".into(),
            uptime: "up 1 hour, 23 minutes".into(),
        };
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        // The three value texts live right of the avatar (x ≥ 385) in
        // the card's three row bands.
        let rows_zone = (385.0, 76.0, 190.0, 88.0);
        let ink = rgba(DashPalette::of(&config).ink);
        let text = count_where(rows_zone, &pixmap, |p| {
            p[3] > 0 && p[0].abs_diff(ink[0]) <= 60 && p[1].abs_diff(ink[1]) <= 60 && p[2].abs_diff(ink[2]) <= 60
        });
        assert!(text > 400, "the real rows draw, got {text}");

        // Empty fields keep the no-data dash — never invented names.
        let quiet = full_model();
        let (pixmap, _) = paint_page(&quiet, &config, DashTab::Dashboard);
        let text = count_where(rows_zone, &pixmap, |p| p[3] > 0 && p != rgba(DashPalette::of(&config).card));
        assert!(text > 0, "the dash rows draw");
        assert!(text < 400, "the dash rows stay sparse, got {text}");
    }

    #[test]
    fn the_resource_bars_fill_bottom_up_from_the_sampler_fractions() {
        use crate::stats::SystemStats;
        let config = config();
        let pal = DashPalette::of(&config);
        let mut model = full_model();
        model.system = Some(SystemStats {
            cpu_load: Some(1.0),
            cpu_temp: None,
            gpu_temp: None,
            gpu_load: None,
            memory_fraction: Some(0.5),
            memory_used_gib: None,
            disk_fraction: Some(0.25),
            disk_used_gib: None,
        });
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        // Column centers: 509 (CPU), 536 (mem), 563 (disk); tracks run
        // y 207..353. A full CPU bar paints accent at BOTH ends.
        let accent = rgba(pal.accent);
        let near = |p: [u8; 4], target: [u8; 4]| p[3] > 0 && (0..3).all(|i| p[i].abs_diff(target[i]) <= 40);
        assert!(near(px(&pixmap, 509, 350), accent), "cpu bottom filled, got {:?}", px(&pixmap, 509, 350));
        assert!(near(px(&pixmap, 509, 212), accent), "cpu top filled at 100%, got {:?}", px(&pixmap, 509, 212));
        // Memory at 50%: the bottom is olive, the top stays track.
        let olive = rgba(pal.olive);
        let track = rgba(pal.track);
        assert!(near(px(&pixmap, 536, 350), olive), "mem bottom filled, got {:?}", px(&pixmap, 536, 350));
        assert!(near(px(&pixmap, 536, 212), track), "mem top empty at 50%, got {:?}", px(&pixmap, 536, 212));
        // Disk at 25%: bottom umber, top track.
        let umber = rgba(pal.umber);
        assert!(near(px(&pixmap, 563, 350), umber), "disk bottom filled, got {:?}", px(&pixmap, 563, 350));
        assert!(near(px(&pixmap, 563, 212), track), "disk top empty at 25%, got {:?}", px(&pixmap, 563, 212));

        // No sample yet: all tracks stay empty with the centered dash.
        let quiet = full_model(); // system: None
        let (pixmap, _) = paint_page(&quiet, &config, DashTab::Dashboard);
        assert!(near(px(&pixmap, 509, 350), track), "no sample keeps the track empty");
        let muted = rgba(pal.muted);
        let dash = count_ring((501.0, 272.0, 16.0, 16.0), &pixmap, 509.0, 280.0, 0.0, 10.0, 0.0, 360.0, |p| near(p, muted));
        assert!(dash > 8, "the no-data dash draws inside the track, got {dash}");
    }

    #[test]
    fn the_bongo_frames_draw_and_the_seal_waits_when_disabled() {
        let config = config();
        let mut model = full_model();
        // Two distinct frames: opaque green and opaque blue.
        let mut a = tiny_skia::Pixmap::new(200, 126).expect("frame a");
        a.fill(tiny_skia::Color::from_rgba8(10, 200, 10, 255));
        let mut b = tiny_skia::Pixmap::new(200, 126).expect("frame b");
        b.fill(tiny_skia::Color::from_rgba8(10, 10, 200, 255));
        model.bongo = Some(std::sync::Arc::from(vec![a, b].into_boxed_slice()));
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        // The card's foot (609..772 × 338..420) carries the fitted frame.
        let green = count_where((640.0, 350.0, 100.0, 60.0), &pixmap, |p| p[1] > 120 && p[0] < 100 && p[2] < 100);
        assert!(green > 3000, "the bongo frame draws in the card's foot, got {green}");

        // The pace's frame index selects the frame (frame 1 → blue).
        model.bongo_frame = 1;
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        let blue = count_where((640.0, 350.0, 100.0, 60.0), &pixmap, |p| p[2] > 120 && p[0] < 100 && p[1] < 100);
        assert!(blue > 3000, "the advanced frame draws, got {blue}");

        // Toggle off: the seal returns even with frames loaded.
        let mut doc = profile::document().expect("the Ink preset parses");
        doc.dashboard.bongo_cat = false;
        let off_config = BarConfig::new(doc).expect("the preset resolves");
        let (pixmap, _) = paint_page(&model, &off_config, DashTab::Dashboard);
        let seal_zone = (640.0, 350.0, 100.0, 60.0);
        let green_off = count_where(seal_zone, &pixmap, |p| p[1] > 120 && p[0] < 100 && p[2] < 100);
        assert_eq!(green_off, 0, "the toggle keeps the bongo off");
        let accent_off = rgba(DashPalette::of(&off_config).accent);
        let seal = count_where(seal_zone, &pixmap, |p| (0..3).all(|i| p[i].abs_diff(accent_off[i]) <= 30) && p[3] > 0);
        assert!(seal > 500, "the seal returns when disabled, got {seal}");

        // Undecodable frames (None) land on the same seal branch.
        let mut no_frames = full_model();
        no_frames.bongo = None;
        let (pixmap, _) = paint_page(&no_frames, &config, DashTab::Dashboard);
        let seal_zone = (640.0, 350.0, 100.0, 60.0);
        let green = count_where(seal_zone, &pixmap, |p| p[1] > 120 && p[0] < 100 && p[2] < 100);
        assert_eq!(green, 0, "no bongo without frames");
        let accent = rgba(DashPalette::of(&config).accent);
        let seal = count_where(seal_zone, &pixmap, |p| (0..3).all(|i| p[i].abs_diff(accent[i]) <= 30) && p[3] > 0);
        assert!(seal > 500, "the seal keeps the card dressed, got {seal}");
    }

    #[test]
    fn the_calendar_dims_adjacent_month_days_and_discs_today() {
        let config = config();
        let pal = DashPalette::of(&config);
        // full_model's today: 2026-12-04 (a Friday) — first cell Nov 30.
        let model = full_model();
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        let muted = rgba(pal.muted);
        let near = |p: [u8; 4], target: [u8; 4]| p[3] > 0 && (0..3).all(|i| p[i].abs_diff(target[i]) <= 40);
        // Grid rows0 = 231 → row 0 cell centers at y 246. The first cell
        // (Nov 30) is dimmed muted; today's disc (Dec 4, Friday = col 4)
        // is accent at its cell center.
        let col_w = (CALENDAR_SIZE.0 - 24.0) / 7.0;
        let cell_cx = |col: f32| 125.0 + 12.0 + col * col_w + (col_w - 30.0) / 2.0 + 15.0;
        let dimmed = count_ring((cell_cx(0.0) - 15.0, 234.0, 30.0, 24.0), &pixmap, cell_cx(0.0), 246.0, 0.0, 15.0, 0.0, 360.0, |p| near(p, muted));
        assert!(dimmed > 8, "the leading Nov 30 draws dimmed, got {dimmed}");
        assert!(near(px(&pixmap, cell_cx(4.0) as i32, 246), rgba(pal.accent)), "today's disc, got {:?}", px(&pixmap, cell_cx(4.0) as i32, 246));
    }

    #[test]
    fn the_avatar_covers_its_disc_and_the_initial_falls_back() {
        let config = config();
        let mut model = full_model();
        let mut face = tiny_skia::Pixmap::new(64, 64).expect("face");
        face.fill(tiny_skia::Color::from_rgba8(200, 40, 40, 255));
        model.avatar = Some(std::sync::Arc::new(face));
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        // The avatar disc center: (305, 120), r 38 — red inside.
        let red = count_ring((275.0, 90.0, 60.0, 60.0), &pixmap, 305.0, 120.0, 0.0, 36.0, 0.0, 360.0, |p| p[0] > 120 && p[1] < 100 && p[2] < 100);
        assert!(red > 3000, "the face covers the disc, got {red}");

        // No face: the accent disc keeps the initial (on-accent ink).
        let quiet = full_model();
        let (pixmap, _) = paint_page(&quiet, &config, DashTab::Dashboard);
        let on_accent = rgba(DashPalette::of(&config).on_accent);
        let initial = count_ring((275.0, 90.0, 60.0, 60.0), &pixmap, 305.0, 120.0, 0.0, 36.0, 0.0, 360.0, |p| (0..3).all(|i| p[i].abs_diff(on_accent[i]) <= 60) && p[3] > 0);
        assert!(initial > 30, "the fallback initial draws, got {initial}");
    }

    /// F17 T12 fixture (offscreen only — never a screenshot): renders
    /// the rebuilt Dashboard tab to PNGs under a temp dir so a human
    /// eye can compare against ref/4.png. Run with:
    /// `cargo test -- --ignored render_t12_dashboard --nocapture
    ///  ` (OH_SHELL_T12_OUT overrides the destination).
    #[test]
    #[ignore]
    fn render_t12_dashboard() {
        let config = config();
        let out = std::path::PathBuf::from(
            std::env::var("OH_SHELL_T12_OUT").unwrap_or_else(|_| std::env::temp_dir().display().to_string()),
        );
        std::fs::create_dir_all(&out).expect("fixture dir");

        // The everything-loaded card: weather, user rows, sampler data,
        // avatar and bongo frames — the ref/4.png shape.
        use crate::stats::SystemStats;
        let mut model = full_model();
        model.weather = Some(crate::weather::Snapshot { temp_c: Some(15.4), code: Some(0) });
        model.user = UserInfo {
            distro: "CachyOS Linux".into(),
            compositor: "niri".into(),
            uptime: "up 1 hour, 23 minutes".into(),
        };
        model.system = Some(SystemStats {
            cpu_load: Some(0.42),
            cpu_temp: Some(52.0),
            gpu_temp: None,
            gpu_load: None,
            memory_fraction: Some(0.61),
            memory_used_gib: Some(9.3),
            disk_fraction: Some(0.55),
            disk_used_gib: Some(130.0),
        });
        let mut face = tiny_skia::Pixmap::new(64, 64).expect("face");
        face.fill(tiny_skia::Color::from_rgba8(180, 60, 90, 255));
        model.avatar = Some(std::sync::Arc::new(face));
        let bytes = crate::gif::decode(crate::gif::BONGO_ASSET).expect("the asset decodes");
        let frames: Vec<tiny_skia::Pixmap> = bytes.frames.into_iter().map(|f| f.pixmap).collect();
        model.bongo = Some(std::sync::Arc::from(frames.into_boxed_slice()));
        let (pixmap, _) = paint_page(&model, &config, DashTab::Dashboard);
        std::fs::write(out.join("t12-dashboard.png"), pixmap.encode_png().expect("png"))
            .expect("write dashboard");

        // The offline placeholder: no weather, no sample, no face, no
        // bongo (seal) — the honest degraded card.
        let quiet = quiet_model();
        let (pixmap, _) = paint_page(&quiet, &config, DashTab::Dashboard);
        std::fs::write(out.join("t12-dashboard-quiet.png"), pixmap.encode_png().expect("png"))
            .expect("write quiet");
        println!("t12 fixtures under {}", out.display());
    }
}


