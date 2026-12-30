//! F15 T4: the framed desktop's Wayland surfaces — one thin strip set per
//! output, the redraw lifecycle, and the mapping the routing unit consumes.
//!
//! [`DesktopFrame`] adopts the shell's shell/compositor/shm handles (the
//! same place that creates the bar, banner and OSD surfaces) and owns the
//! per-output strip surfaces: the left rail, the top/right/bottom frame
//! strips — each mapped only when its [`StripPlan`] buffer is non-empty
//! (empty strips never create a surface). Placement, input regions,
//! buffer sizing and the configure lifecycle are all restatements of the
//! pure policies below; the painting itself stays in [`frame`](super::frame)
//! ([`paint_strip`](super::frame::paint_strip)) and
//! [`rail`](crate::render::rail) ([`paint_rail`](crate::render::rail::paint_rail))
//! — this module only makes the pixels appear.
//!
//! Surface contract (S1-S2):
//!
//! - **Placement.** Every strip is one `Layer::Top` surface. The frame
//!   strips anchor on all four edges with size `(0, 0)` — the layer-shell
//!   fill idiom — and their [`Placement::margins`] carve out exactly
//!   their [`StripPlan`] rectangle; the compositor therefore fills the
//!   true usable area even when our screen assumption is stale, and
//!   every configure reports the real per-axis size, which
//!   [`adopt_configure_size`] folds back into the screen size (an
//!   output that had not reported its mode at creation self-corrects on
//!   the first configure; so do resolution changes). The rail instead
//!   anchors LEFT+TOP+BOTTOM with an explicit width: wlroots accumulates
//!   a zone only for a single-edge axis, so all-four anchoring would
//!   silently void its reservation. Configure echoes are clamped to the
//!   real output size (`wl_output`), so a stale or mismatched echo can
//!   never ratchet the geometry.
//! - **Exclusive zones without double offsets.** The rail reserves its
//!   width once (`desktop.rail.width`); the frame strips reserve nothing
//!   and are themselves immune to every other surface's exclusive zones
//!   (zone −1). Their geometry is already exact — margins carry the rail
//!   inset — so a compositor-side displacement would offset them a second
//!   time (the rail's zone shares their anchored edges); −1 is what keeps
//!   the frame pinned. The 6 px border strips overlap window edges by at
//!   most the border thickness; the rail is the reservation that matters.
//! - **Scale.** `set_buffer_scale` convention, like the bar/banner/OSD:
//!   `set_size` and margins are LOGICAL surface units, buffers and
//!   damage are device pixels. [`scaled_config`] and [`device_geometry`]
//!   build the painting-space geometry (logical × scale), and
//!   [`scale_plan`] lifts the logical plan into device pixels — one
//!   scale application each, never two.
//! - **Input regions.** [`surface_local_inputs`] converts a strip's
//!   interactive rects from screen coordinates to surface-local logical
//!   coordinates (buffer origin subtracted), so the transparent shadow
//!   and corner margins never intercept the pointer. Fail-closed, like
//!   the OSD's empty region: a strip whose region cannot be created is
//!   never mapped.
//! - **No full-screen idle allocation.** Each strip's pool starts at its
//!   idle buffer bytes ([`strip_pool_bytes`], double-buffered); the
//!   preset's four strips stay under a tenth of one full-screen canvas.
//!   Drawers grow their own edge's pool on demand, and a closed drawer
//!   swaps it back down (T10: the pool rides the CURRENT plan, never
//!   the historical maximum).
//! - **Redraw lifecycle.** [`StripLifecycle`] is the per-strip ack gate:
//!   a strip draws only once its configure has landed (sctk acks before
//!   delivering, the bar's convention), every configure and every
//!   [`DesktopFrame::mark_dirty`] schedules one redraw, and the shell's
//!   ordinary `dirty_all` → `draw` sweep drives it with the real
//!   [`BarModel`](crate::render::BarModel). Drawers re-plan per draw:
//!   the sizes ride the measured boxes (T5's bridge, real panels since
//!   T7), starting from the reference preset until the first draw
//!   measures.
//!
//! The horizontal bar path is untouched: the shell creates
//! [`DesktopFrame`]s instead of bars only when `desktop.enabled` is true.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use crate::desktop::drawer::{self, DrawerSizes, DrawerSpans, DrawerState};
use crate::desktop::frame::{self, Edge, FrameGeometry, FramePlan, PixelRect, StripPlan};
use crate::desktop::launcher::{
    LauncherInput, LauncherKeyOutcome, LauncherMode, LauncherMods, ThumbCache, WheelSteps, ACTIONS,
};
use crate::desktop::popout::PopoutPointerHit;
use crate::desktop::DesktopConfig;
use crate::launcher_catalog::Catalog;
use crate::render::controls::{self, ControlTarget, ControlsLayout, Panel, PanelHole, SliderKind};
use crate::render::dashboard::{self, DashLayout, DashTab, DashTarget};
use crate::render::launcher::{
    self, LauncherEntry, LauncherItem, LauncherLayout, LauncherPage, LauncherTarget,
    WallpaperLayout, WallpaperPage, WallpaperThumb,
};
use crate::render::popout::{self as render_popout, PopoutLayout, PopoutRow};
use crate::render::rail::{self, RailLayout};
use crate::render::{BarConfig, BarModel, Rect, TextEngine};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region, SurfaceData};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface, LayerSurfaceData,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::Shm;
use wayland_client::protocol::{wl_callback, wl_output, wl_shm, wl_surface};
use wayland_client::protocol::wl_output::Transform;
use wayland_client::{Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

// ---------------------------------------------------------------------------
// Pure policies
// ---------------------------------------------------------------------------

/// Shm slots per strip pool (double-buffered, like the OSD's pool).
pub const POOL_SLOTS: usize = 2;
/// Layer-shell namespace of every desktop strip surface.
pub const NAMESPACE: &str = "oh-shell-desktop";
/// Screen edges in canonical order ([`FramePlan`] field order).
pub const EDGES: [Edge; 4] = [Edge::Left, Edge::Top, Edge::Right, Edge::Bottom];

// ---------------------------------------------------------------------------
// Drawer sizes measured from content (F15 T5 S3, real panels since F15 T7)
// ---------------------------------------------------------------------------

/// The launcher drawer's measured height at the pinned FOUR rows (the
/// pinned caelestia-ink content): the test anchor that pins the 21/16
/// fractions — `measured_height(4)` lands exactly here. Since T4 the
/// drawer boots and measures at the reference's `maxShown` (7) instead:
/// see [`measured_sizes`] and the draw's live re-measure.
#[allow(dead_code)] // pinned documentation; the live geometry re-measures
pub const LAUNCHER_HEIGHT: f32 = 325.0;

/// Measures the drawer boxes from the model they will draw — the
/// reference measures its panels at runtime. T7's real panels replaced
/// the proxies: the notification corner's height measures its center
/// model (the rows that fit the viewport, the open header when a center
/// shows, nothing at all when no center does — a closed corner has no
/// drawer), and the controls drawer's height measures its level rows
/// (the mic row hides without a source). The launcher and dashboard
/// contents stay the pinned constants (four in-view rows; the pinned
/// Dashboard tab's 800×446 box for every tab — the reference reshapes
/// per tab, Media 800×392 and Performance 800×360, a divergence
/// documented at `render::dashboard` until a `DrawerSizes` change
/// lands). Pure arithmetic: no clocks, channels or surfaces.
pub fn measured_sizes(model: &BarModel) -> DrawerSizes {
    DrawerSizes {
        dashboard: drawer::DASHBOARD_SIZE,
        launcher_width: drawer::LAUNCHER_WIDTH,
        // F16 T4: the launcher boots at the reference's maxShown (7)
        // rows — the full page — until the draw re-measures from the
        // live typed state.
        launcher_height: launcher::measured_height(launcher::MAX_SHOWN),
        notes_height: controls::notes_panel_height(
            model.notif_center.as_ref().map_or(0, |center| center.rows.len()),
            model.notif_center.is_some(),
        ),
        controls_height: controls::controls_panel_height(model),
        // F17 T14: the toast stack's boot depth — one note card — until
        // the draw re-measures the wrapped rows into the presence's own
        // morph. An empty stack measures ZERO: the corner never shows an
        // empty toast box, and the `[notifications] enabled` gate rides
        // the same rule (no rows → no box).
        toasts_depth: if model.toasts.is_empty() {
            0.0
        } else {
            controls::toasts_boot_depth()
        },
        popout: drawer::DrawerSizes::reference().popout,
    }
}

/// One strip's layer-surface placement request: the anchor/margins/size
/// triple sent with `set_*` before the first commit. `size` is logical;
/// `0` marks a fill axis (anchored on both ends). Margins follow SCTK's
/// `set_margin` order — `(top, right, bottom, left)` — in logical px.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub anchor: smithay_client_toolkit::shell::wlr_layer::Anchor,
    pub margins: (i32, i32, i32, i32),
    pub size: (u32, u32),
    pub exclusive_zone: i32,
}

/// The placement for a strip whose [`StripPlan::buffer`] is `rect` on a
/// `screen` (logical px). The rail (`exclusive_zone >= 0`) anchors
/// LEFT+TOP+BOTTOM with an explicit width — wlroots accumulates a zone
/// only for a single-edge axis, so all-four anchoring would void the
/// reservation. Strips (zone −1) anchor all four edges and fill exactly
/// the rect via margins against the FULL screen area, immune to every
/// other surface's reservation (no double offsets).
///
/// A rail with zero width has no zone to accumulate, and its explicit-width
/// form would carry a zero width without the RIGHT anchor — the layer-shell
/// protocol error that killed the live client. It takes the fill idiom
/// instead: with the same margins a fill surface is exactly that zero-width
/// rect, and every zero dimension then has both matching anchors.
pub fn placement(rect: PixelRect, screen: (u32, u32), exclusive_zone: i32) -> Placement {
    let right = (screen.0 as i32 - rect.x - rect.width as i32).max(0);
    let bottom = (screen.1 as i32 - rect.y - rect.height as i32).max(0);
    // SCTK/protocol margin order: (top, right, bottom, left).
    let margins = (rect.y, right, bottom, rect.x);
    let (anchor, size) = if exclusive_zone >= 0 && rect.width > 0 {
        // The rail: wlroots accumulates an exclusive zone only for an axis
        // anchored to a single edge, so anchor LEFT + TOP + BOTTOM with an
        // explicit width; margins 0 keep the reserve exactly the zone.
        (Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, (rect.width, 0))
    } else {
        // The frame strips (and a degenerate rail): fill between margins
        // against the FULL screen area (zone −1 ignores other surfaces'
        // reservations — no double offsets, and immune to displacement).
        (Anchor::all(), (0, 0))
    };
    Placement { anchor, margins, size, exclusive_zone }
}

/// Exclusive zones per edge (in [`EDGES`] order) from the frame's
/// reservations: the rail reserves its width; every other strip reserves
/// nothing (−1) and is never displaced (no double offsets).
pub fn exclusive_zones(reservations: [(Edge, u32); 4]) -> [i32; 4] {
    let mut zones = [-1i32; 4];
    for (index, (edge, width)) in reservations.into_iter().enumerate() {
        if edge == Edge::Left {
            zones[index] = width as i32;
        }
    }
    zones
}

/// A strip's interactive rects in surface-local logical coordinates: the
/// plan's screen-space input rects with the buffer origin subtracted.
pub fn surface_local_inputs(strip: &StripPlan) -> Vec<(i32, i32, i32, i32)> {
    strip
        .input
        .iter()
        .map(|rect| {
            (
                rect.x - strip.buffer.x,
                rect.y - strip.buffer.y,
                rect.width as i32,
                rect.height as i32,
            )
        })
        .collect()
}

/// The desktop knobs that size pixels, scaled for the painting space
/// (`scale` = buffer scale): rail width and every frame thickness/radius
/// in device px. Layout knobs (groups, fonts, motion) are untouched.
pub fn scaled_config(config: &DesktopConfig, scale: u32) -> DesktopConfig {
    let mut scaled = config.clone();
    scaled.rail.width = scaled.rail.width.saturating_mul(scale);
    scaled.frame.border = scaled.frame.border.saturating_mul(scale);
    scaled.frame.screen_radius = scaled.frame.screen_radius.saturating_mul(scale);
    scaled.frame.drawer_radius = scaled.frame.drawer_radius.saturating_mul(scale);
    scaled
}

/// The painting-space geometry for `screen` (logical) at `scale`:
/// [`FrameGeometry::from_config`] over [`scaled_config`] and device
/// screen extents. `None` keeps the desktop off (degenerate screen or
/// disabled profile), exactly like the logical geometry.
pub fn device_geometry(
    config: &DesktopConfig,
    screen: (u32, u32),
    scale: u32,
) -> Option<FrameGeometry> {
    FrameGeometry::from_config(
        &scaled_config(config, scale),
        screen.0.saturating_mul(scale),
        screen.1.saturating_mul(scale),
    )
}

/// One rect lifted into device pixels (painting space).
pub fn scale_rect(rect: PixelRect, scale: u32) -> PixelRect {
    PixelRect {
        x: rect.x.saturating_mul(scale as i32),
        y: rect.y.saturating_mul(scale as i32),
        width: rect.width.saturating_mul(scale),
        height: rect.height.saturating_mul(scale),
    }
}

/// One drawer span lifted into device pixels (edge geometry for the
/// painting-space [`FrameGeometry`]).
pub fn scale_span(span: frame::Span, scale: u32) -> frame::Span {
    let scale = scale.max(1) as f32;
    frame::Span {
        from: span.from * scale,
        to: span.to * scale,
        depth: span.depth * scale,
        radius: span.radius * scale,
    }
}

/// The notification corner as an edge span pinned to the screen's
/// top-right (radius 0: the profile's drawer-radius fallback); a closed
/// box snaps to [`frame::Span::CLOSED`].
fn corner_span(width: f32, corner: (f32, f32)) -> frame::Span {
    if corner.0 > 0.0 && corner.1 > 0.0 {
        frame::Span { from: width - corner.0, to: width, depth: corner.1, radius: 0.0 }
    } else {
        frame::Span::CLOSED
    }
}

/// Applies measured drawer spans (T5) to both painting geometries: the
/// logical spans verbatim, the device spans lifted once by `scale` —
/// never scaled twice. Pure, so the idle and reload paths stay testable.
pub fn apply_drawer_spans(
    logical: &mut FrameGeometry,
    device: &mut FrameGeometry,
    spans: &DrawerSpans,
    scale: u32,
) {
    logical.top = spans.top;
    logical.right = spans.right;
    logical.bottom = spans.bottom;
    logical.left = spans.left;
    logical.osd = spans.osd;
    logical.popout = spans.popout;
    logical.corner = corner_span(logical.width, spans.corner);
    device.top = scale_span(spans.top, scale);
    device.right = scale_span(spans.right, scale);
    device.bottom = scale_span(spans.bottom, scale);
    device.left = scale_span(spans.left, scale);
    device.osd = scale_span(spans.osd, scale);
    device.popout = scale_span(spans.popout, scale);
    device.corner = corner_span(device.width, (spans.corner.0 * scale.max(1) as f32, spans.corner.1 * scale.max(1) as f32));
    // F16 S4: the drawer scrim rides the SESSION alone (the reference's
    // ContentWindow.qml dims for `screenState.session` and nothing
    // else): its eased depth fraction, so the scrim fades in and out
    // with the drawer's own animation. Every hover-opened drawer — the
    // OSD panel included — leaves the fraction at 0.
    let session_fraction = session_scrim_fraction(&spans.right);
    logical.scrim = session_fraction;
    device.scrim = session_fraction;
}

/// The session drawer's scrim fraction for one right-edge span (F16 S4):
/// its eased depth as a fraction of the session's full width, zero when
/// closed. S27 keeps this computed from SHOWN spans even when the strips'
/// geometry unions in the settled targets — the fade IS the animation.
pub fn session_scrim_fraction(right: &frame::Span) -> f32 {
    (right.depth / crate::desktop::drawer::SESSION_SIZE.0)
        .clamp(0.0, 1.0)
        * (*right != frame::Span::CLOSED) as u8 as f32
}

/// The first differing field between two plans (S27 diagnosis): names
/// the edge and whether the buffer rect or an input rect moved.
fn plan_diff(a: &frame::FramePlan, b: &frame::FramePlan) -> String {
    for (edge, (x, y)) in [
        ("left", (&a.left, &b.left)),
        ("top", (&a.top, &b.top)),
        ("right", (&a.right, &b.right)),
        ("bottom", (&a.bottom, &b.bottom)),
    ] {
        if x.buffer != y.buffer {
            return format!("{edge} buffer {:?} -> {:?}", y.buffer, x.buffer);
        }
        if x.input != y.input {
            return format!("{edge} input {:?} -> {:?}", y.input, x.input);
        }
    }
    "none".to_string()
}

/// The whole plan lifted into device pixels: buffers for
/// [`super::frame::paint_strip`], inputs scaled along so the device plan
/// is the logical picture at `scale` — one scale application, never two.
pub fn scale_plan(plan: &FramePlan, scale: u32) -> FramePlan {
    let lift = |strip: &StripPlan| StripPlan {
        edge: strip.edge,
        buffer: scale_rect(strip.buffer, scale),
        input: strip.input.iter().map(|rect| scale_rect(*rect, scale)).collect(),
    };
    FramePlan {
        left: lift(&plan.left),
        top: lift(&plan.top),
        right: lift(&plan.right),
        bottom: lift(&plan.bottom),
    }
}

/// Double-buffered pool bytes for a strip buffer (device px).
/// S27: how long a strip's commit gate waits for the compositor's
/// frame callback before the strip draws anyway. Real sway fires the
/// done on the output's frame clock (vsync); an idle output that cycles
/// frames only on damage must not deadlock a mid-leg strip — the old
/// behavior starved the whole animation until the next pointer event.
const FRAME_GATE_MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

pub fn strip_pool_bytes(rect: PixelRect) -> usize {
    rect.width as usize * rect.height as usize * 4 * POOL_SLOTS
}

/// Replaces the plan's per-strip input rects with another (SHOWN) plan's,
/// clipped into the plan's own buffers (S27): buffers cover the union
/// geometry; the interactive area stays exactly what is painted.
fn clip_plan_inputs(plan: &mut FramePlan, shown: &FramePlan) {
    for (strip, shown_strip) in [
        (&mut plan.left, &shown.left),
        (&mut plan.top, &shown.top),
        (&mut plan.right, &shown.right),
        (&mut plan.bottom, &shown.bottom),
    ] {
        let buffer = strip.buffer;
        strip.input = shown_strip
            .input
            .iter()
            .filter_map(|rect| intersect_rect(*rect, buffer))
            .collect();
    }
}

/// The intersection of two pixel rects, `None` when empty.
fn intersect_rect(a: PixelRect, b: PixelRect) -> Option<PixelRect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width as i32).min(b.x + b.width as i32);
    let y1 = (a.y + a.height as i32).min(b.y + b.height as i32);
    (x1 > x0 && y1 > y0).then_some(PixelRect {
        x: x0,
        y: y0,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

/// The edges whose planned buffers are non-empty — the only edges that
/// get a surface ([`DesktopFrame`] maps nothing else).
pub fn wanted_strips(plan: &FramePlan) -> Vec<Edge> {
    EDGES
        .iter()
        .copied()
        .filter(|edge| {
            let buffer = plan_edge(plan, *edge).buffer;
            buffer.width > 0 && buffer.height > 0
        })
        .collect()
}

/// The strip plan for `edge`.
pub fn plan_edge(plan: &FramePlan, edge: Edge) -> &StripPlan {
    match edge {
        Edge::Left => &plan.left,
        Edge::Top => &plan.top,
        Edge::Right => &plan.right,
        Edge::Bottom => &plan.bottom,
    }
}

/// Folds a strip's configure echo back into the screen size when a FILL
/// axis reports different extents: echo plus that axis's margins is the
/// screen extent. Guards that keep a stale or mismatched configure from
/// ratcheting the geometry (the F15 reproduction committed width=17954
/// on a 1280×800 output): only fill axes are read (the rail's explicit
/// width echo is a client-chosen size, never ours to read), the
/// candidate is clamped to `max` — the real output's logical size, from
/// `wl_output` — and a `None` bound adopts nothing. Zero echo
/// dimensions report nothing for their axis. `None` when unchanged.
///
/// S27 (the live sway flap): a candidate BELOW the authoritative bound is
/// refused too. A fill echo smaller than the output legitimately happens
/// whenever one of OUR OWN strips is squeezed by another surface's
/// exclusive zone — the bottom frame band under an open launcher drawer
/// echoed height 19 with margin 879, and the fold used to adopt
/// "screen height 898", then the next strip's echo restored 1080: the
/// whole frame plan flapped two geometries ~80×/s, repainting every
/// strip (up to 88 Mpx/s of damage) for the rest of the session. The
/// fold's one honest job is refining the initial guess toward the
/// output's real size; an echo that disagrees with `max` while `max` is
/// known is drawer geometry, not screen evidence.
pub fn adopt_configure_size(
    screen: (u32, u32),
    fill: (bool, bool),
    margins: (i32, i32, i32, i32),
    new_size: (u32, u32),
    max: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let Some((max_w, max_h)) = max else {
        return None; // no real output size known: never adopt
    };
    // (top, right, bottom, left): width insets are right + left, height
    // insets are top + bottom; each candidate clamps to the real output.
    let width = (fill.0 && new_size.0 > 0)
        .then(|| (new_size.0 + margins.1.max(0) as u32 + margins.3.max(0) as u32).min(max_w));
    let height = (fill.1 && new_size.1 > 0)
        .then(|| (new_size.1 + margins.0.max(0) as u32 + margins.2.max(0) as u32).min(max_h));
    // S27: an echoed candidate is honest only when it CONFIRMS the
    // bound, REVEALS more screen than the current guess, or sits AT the
    // current screen (a fixpoint: nothing learned, nothing at risk).
    // Anything else — in particular a candidate below the bound and
    // smaller than the current screen — is our own drawer squeeze (see
    // the doc comment) or transient echo noise: refuse.
    let honest = |candidate: Option<u32>, bound: u32, current: u32| {
        candidate.map_or(true, |c| c == bound || c > current || c == current)
    };
    if !honest(width, max_w, screen.0) || !honest(height, max_h, screen.1) {
        return None;
    }
    let width = width.unwrap_or(screen.0);
    let height = height.unwrap_or(screen.1);
    if (width, height) == screen {
        return None;
    }
    Some((width, height))
}
/// Which output event a desktop frame is handling (both orders occur in
/// practice: `update_output` can deliver the true size before the frame's
/// surfaces ever enter the output — the inverse-order reproduction).
pub enum FrameEvent {
    /// A strip surface entered the output: identity becomes known now.
    Enter,
    /// The output re-reported its state (mode/scale batch).
    OutputUpdate,
}

/// What a desktop-frame output event needs from the shell: record the
/// identity (`adopt`) and/or re-plan to a screen (`reload`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameEventPlan {
    pub adopt: bool,
    pub reload: Option<(u32, u32)>,
}

/// The event-order-agnostic decision shared verbatim by the live
/// `surface_enter` and `update_output` handlers:
///
/// - `Enter` always adopts (identity is what the enter delivers) and
///   reconciles in the same breath — the mode may already be known
///   (`update_output` ran first, or the global predates the surfaces),
///   so the guessed fallback cannot outlive the association even if no
///   later output event ever arrives. The adopt marks the frame dirty:
///   its per-output model may differ.
/// - `OutputUpdate` can only reload an already-associated frame (its
///   output proxy matches); a nameless frame's surfaces may enter any
///   output, so its identity — and its size — wait for `Enter`. It never
///   adopts: identity is `Enter`'s alone.
///
/// Unchanged or unknown reports reload nothing, so repeated batches and
/// the reload's own configure echoes cannot loop.
pub fn frame_event_plan(
    event: FrameEvent,
    associated: bool,
    current: (u32, u32),
    reported: Option<(u32, u32)>,
) -> FrameEventPlan {
    match event {
        FrameEvent::Enter => FrameEventPlan { adopt: true, reload: reconciled_screen(current, reported) },
        FrameEvent::OutputUpdate => FrameEventPlan {
            adopt: false,
            reload: if associated { reconciled_screen(current, reported) } else { None },
        },
    }
}

/// The screen a frame should re-plan to after the output reports its
/// logical size — possibly late: the mode can land after creation, when
/// the shell had to guess (the 1920×1080 fallback), and configure
/// adoption is disabled without a known bound. `Some(size)` only when
/// the report is known AND differs (clamped to ≥1); `None` keeps the
/// current plan — `update_output` fires on every output event batch, so
/// an unchanged report must never churn (no reload loop).
pub fn reconciled_screen(current: (u32, u32), reported: Option<(u32, u32)>) -> Option<(u32, u32)> {
    let size = (reported?.0.max(1), reported?.1.max(1));
    (size != current).then_some(size)
}

/// The most reliable logical screen size for an output: the reported
/// logical size when the compositor provides one (zxdg_output — often
/// absent), else the current `wl_output` mode (device pixels) divided by
/// the scale with rotated transforms swapping the axes (R3-1). `None`
/// when neither is known.
pub fn resolved_screen(
    logical_size: Option<(i32, i32)>,
    current_mode: Option<(i32, i32)>,
    scale_factor: i32,
    transform: Transform,
) -> Option<(u32, u32)> {
    if let Some((w, h)) = logical_size {
        return Some((w.max(1) as u32, h.max(1) as u32));
    }
    // R3-1: no logical size (zxdg_output absent) — the current mode is
    // device pixels: divide by the scale, swap for rotated transforms.
    let (w, h) = current_mode?;
    let scale = scale_factor.max(1) as u32;
    let (lw, lh) = ((w.max(0) as u32 / scale).max(1), (h.max(0) as u32 / scale).max(1));
    let swapped = matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    );
    Some(if swapped { (lh, lw) } else { (lw, lh) })
}

/// What a transactional pool growth did (R4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrowthOutcome {
    /// The current pool already satisfies the requirement: untouched.
    NoGrowth,
    /// A fresh pool was constructed and committed (swapped in).
    Grew,
    /// Construction failed: nothing was committed; the old pool stays
    /// untouched and the caller must park the strip.
    Failed,
}

/// What a strip's pool must do to satisfy the CURRENT plan (T10
/// buffers-under-demand). The pool rides the plan instead of the
/// historical maximum: a drawer's open plan grows it, the idle plan
/// shrinks it back, and an already-right-sized pool swaps nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolResize {
    /// The pool already matches the plan: nothing to swap, no park.
    SameSize,
    /// The plan needs more bytes: a transactional growth; a failed
    /// construction parks the strip as today (R4).
    Grow { bytes: usize },
    /// The plan needs fewer bytes (a drawer closed): a transactional
    /// shrink back to exactly the plan's size; a failed construction
    /// keeps the oversized pool — it still satisfies the plan, so the
    /// strip never parks for a shrink.
    Shrink { bytes: usize },
}

/// Transactional pool growth (R4): sctk's `resize` records the new
/// length before its fallible resize (raw.rs), so a failed in-place
/// growth would leave a poisoned pool trusting unaddressed bytes —
/// subsequent replans would draw into stale memory. Instead, a fresh
/// pool is constructed at `required` and handed to `commit` ONLY on
/// success; on failure the old pool stays untouched and the caller
/// parks the strip until the next growth attempt succeeds (a no-growth
/// replan keeps the latch — it cannot guarantee a safe pool).
pub fn transactional_growth<P, E>(
    current_len: usize,
    required: usize,
    construct: impl FnOnce(usize) -> Result<P, E>,
    mut commit: impl FnMut(P),
) -> GrowthOutcome {
    if current_len >= required {
        return GrowthOutcome::NoGrowth;
    }
    match construct(required) {
        Ok(pool) => {
            commit(pool);
            GrowthOutcome::Grew
        }
        Err(_) => GrowthOutcome::Failed,
    }
}

/// The pool resize one replan demands for one strip. Pure so tests pin
/// the byte deltas across a drawer cycle without Wayland.
pub fn pool_resize(current_len: usize, required: usize) -> PoolResize {
    if current_len < required {
        PoolResize::Grow { bytes: required }
    } else if current_len > required {
        PoolResize::Shrink { bytes: required }
    } else {
        PoolResize::SameSize
    }
}

/// The shrink counterpart of [`transactional_growth`] (T10): a fresh
/// pool at the plan's size is constructed and handed to `commit` ONLY
/// on success; a failure commits nothing and the caller keeps the
/// current oversized pool — it still satisfies the plan, so a shrink
/// never parks (that remains a growth failure's outcome, as today).
pub fn transactional_shrink<P, E>(
    required_bytes: usize,
    construct: impl FnOnce(usize) -> Result<P, E>,
    mut commit: impl FnMut(P),
) -> Result<(), E> {
    construct(required_bytes).map(|pool| {
        commit(pool);
    })
}

/// The pure re-plan core shared by creation and reload: geometries,
/// plans and zones for (config, screen, scale) — `None` when the profile
/// is disabled (the caller unmaps everything).
pub fn replan(
    config: &DesktopConfig,
    screen: (u32, u32),
    scale: u32,
) -> Option<(FrameGeometry, FrameGeometry, FramePlan, FramePlan, [i32; 4])> {
    let scale = scale.max(1);
    let logical = FrameGeometry::from_config(config, screen.0, screen.1)?;
    let device = device_geometry(config, screen, scale)?;
    let plan = logical.plan();
    let device_plan = scale_plan(&plan, scale);
    let zones = exclusive_zones(logical.reservations());
    Some((logical, device, plan, device_plan, zones))
}

/// The rail's PUBLISHED hit-test layout after one rail-hits event. Only
/// a committed left draw publishes — and exactly what that commit
/// painted, so the pixels and the input region certainly agree.
/// Failures and unmaps invalidate (fail-closed); everything else holds
/// (no new evidence, no churn — and one strip's failure never blinds
/// the others).
pub fn rail_hits_after(event: RailHitsEvent, published: Option<RailLayout>) -> Option<RailLayout> {
    match event {
        RailHitsEvent::Committed(layout) => Some(layout),
        RailHitsEvent::DrawFailed | RailHitsEvent::Unmapped => None,
        RailHitsEvent::Other => published,
    }
}

/// A strip failure only concerns the published rail hits on the rail's
/// own edge; another edge's failure is unrelated evidence.
fn rail_event_for(edge: Edge, event: RailHitsEvent) -> RailHitsEvent {
    if edge == Edge::Left {
        event
    } else {
        RailHitsEvent::Other
    }
}

/// Whether one reload's pool-growth failure is evidence against the
/// published rail hits: only a failure that parked the rail's own edge
/// (the left strip) is; another edge's park is unrelated evidence.
fn park_blinds_rail(edge: Edge) -> bool {
    edge == Edge::Left
}

/// F15 T6: the dashboard slot a top-strip press resolves to. `Target`
/// is a routable hit off the published page layout; `Slider` is the
/// media page's seek slider carrying the press fraction (0..=1), the
/// value a release commits.
#[derive(Clone, Debug, PartialEq)]
pub enum DashSlot {
    Target(DashTarget),
    Slider {
        value: f32,
        identity: String,
        owner: String,
    },
}

/// F15 T6/T7: one page's PUBLISHED hit-test layout after one strip draw
/// — the rail's fail-closed rule applied to every page (the dashboard,
/// the controls and session pages, the notification corner): a committed
/// draw publishes exactly what it painted (a commit with no page
/// publishes nothing: a closed drawer has no routable page), a failed
/// draw invalidates (the input region may already carry the new plan
/// while the pixels do not), and a skipped draw holds (a strip that did
/// not attempt a redraw still shows its last committed pixels). The
/// rule is one rule, so one generic function carries it for every
/// page's layout type. Pure so tests pin it without Wayland.
fn page_hits_after<T>(
    outcome: StripDrawOutcome,
    painted: Option<T>,
    published: Option<T>,
) -> Option<T> {
    match outcome {
        StripDrawOutcome::Committed => painted,
        StripDrawOutcome::Failed => None,
        StripDrawOutcome::Skipped => published,
    }
}

/// F15 T6: translates the output-space drawer hole into the top strip's
/// pixmap-local coordinates (the pixmap's origin rides the strip
/// buffer's left edge; its y origin is the screen's top row, so the
/// depth rides verbatim). Pure so tests pin the coordinate contract the
/// page and its published hits share.
fn dashboard_hole_strip_local(hole: dashboard::DashHole, strip_x: f32) -> dashboard::DashHole {
    dashboard::DashHole { from: hole.from - strip_x, to: hole.to - strip_x, depth: hole.depth }
}

/// The clock tick's damage rects (T10): the painted clock item boxes,
/// inflated by a slack margin (text antialiasing), lifted to device px
/// with outward rounding and clamped to the strip buffer — a too-large
/// damage is safe, a too-small one risks stale pixels. `None` — no
/// layout, no clock item, or a clock entirely outside the buffer —
/// means "no confident box": the caller falls back to full-strip
/// damage (over-damage, never stale pixels). The rail's items are
/// rail-local logical px and the left strip's buffer origin is the
/// screen's top-left, so the lift is a plain multiply. Pure so tests
/// pin the numbers without Wayland.
fn clock_damage_rects(
    layout: Option<&RailLayout>,
    scale: u32,
    buffer: PixelRect,
) -> Option<Vec<(i32, i32, i32, i32)>> {
    const CLOCK_DAMAGE_MARGIN: f32 = 12.0;
    let layout = layout?;
    let scale = scale.max(1) as f32;
    let mut rects = Vec::new();
    for item in &layout.items {
        if !matches!(item.target, rail::RailTarget::Clock) {
            continue;
        }
        let (x, y, w, h) = item.rect;
        let x0 = (((x - CLOCK_DAMAGE_MARGIN) * scale).floor() as i32).max(buffer.x);
        let y0 = (((y - CLOCK_DAMAGE_MARGIN) * scale).floor() as i32).max(buffer.y);
        let x1 = (((x + w + CLOCK_DAMAGE_MARGIN) * scale).ceil() as i32)
            .min(buffer.x + buffer.width as i32);
        let y1 = (((y + h + CLOCK_DAMAGE_MARGIN) * scale).ceil() as i32)
            .min(buffer.y + buffer.height as i32);
        let (width, height) = (x1 - x0, y1 - y0);
        if width > 0 && height > 0 {
            rects.push((x0, y0, width, height));
        }
    }
    (!rects.is_empty()).then_some(rects)
}

/// F15 T7: the notification corner's strip-local hole for one showing
/// corner `(width, depth)` on a screen `width` and the top strip's
/// buffer x — the dashboard hole's exact convention (the strip's y
/// origin is the screen's top row, so the depth rides verbatim). Pure.
fn notes_hole_strip_local(corner: (f32, f32), strip_x: f32, screen_width: f32) -> PanelHole {
    PanelHole {
        from: screen_width - corner.0 - strip_x,
        to: screen_width - strip_x,
        depth: corner.1,
    }
}

/// F15 T7: the controls-page slot a strip press resolves to. `Item` is a
/// routable hit off the published page layout (a mute icon, the DND
/// switch, Clear all, a note card, a session button); `Slider` is a
/// level row press with the groove fraction resolved from the published
/// groove (volume, mic, brightness).
#[derive(Clone, Debug, PartialEq)]
pub enum PanelSlot {
    Item(ControlTarget),
    Slider(SliderKind, f64),
}

/// F16 T4: the launcher slot a bottom-strip press resolves to: an entry
/// row, keyed by the catalog id the drawn row rendered. Since T5 (S6) a
/// carousel thumbnail resolves to its image path (the pick). The field
/// routes nothing — the keyboard already sits on the strip while the
/// drawer is open, so a field press needs no target (and the
/// click-outside rule reads the page's hole, not a field slot).
#[derive(Clone, Debug, PartialEq)]
pub enum LauncherSlot {
    App(String),
    /// An action row press runs this action id (the `>` list).
    Action(String),
    /// A wallpaper thumbnail press picks this image.
    Wallpaper(PathBuf),
}

/// The slot under a point in one PUBLISHED launcher layout — pure so the
/// frame method and the offline rehearsals share it. Rows only (the
/// empty state draws no rows and answers nothing there, the reference's
/// own rule; the field routes nothing since T4).
fn launcher_slot_in(layout: &LauncherLayout, x: f32, y: f32) -> Option<LauncherSlot> {
    layout.hit_at(x, y).map(launcher_item_slot)
}

/// The slot one hit item routes: an app row by its catalog key, a
/// carousel thumbnail by its image path.
fn launcher_item_slot(item: &LauncherItem) -> LauncherSlot {
    match &item.target {
        LauncherTarget::App(key) => LauncherSlot::App(key.clone()),
        LauncherTarget::Action(id) => LauncherSlot::Action(id.clone()),
        LauncherTarget::Wallpaper(path) => LauncherSlot::Wallpaper(path.clone()),
    }
}

/// F16 T4 (S5): which launcher slot a press routes. Only an OPEN launcher
/// routes: a closing drawer still shows its last published page, but a
/// press on a row must not relaunch or reopen it (defect 8 of the L8
/// review). Pure so the open gate is pinned without Wayland.
fn launcher_press_slot(
    open: bool,
    published: Option<&LauncherPublished>,
    x: f32,
    y: f32,
) -> Option<LauncherSlot> {
    if !open {
        return None;
    }
    published?.slot_at(x, y)
}

/// F16 T5: the PUBLISHED launcher page's layout — the app page's or the
/// carousel's, whichever the last committed bottom-strip draw painted.
/// The hit-test methods mirror [`LauncherLayout`]'s so every consumer
/// (slots, hover, the click-outside hole) stays type-blind.
#[derive(Clone, Debug, PartialEq)]
enum LauncherPublished {
    Apps(LauncherLayout),
    Wallpaper(WallpaperLayout),
}

impl LauncherPublished {
    fn hit_at(&self, x: f32, y: f32) -> Option<&LauncherItem> {
        match self {
            LauncherPublished::Apps(layout) => layout.hit_at(x, y),
            LauncherPublished::Wallpaper(layout) => layout.hit_at(x, y),
        }
    }

    fn hole_contains(&self, x: f32, y: f32) -> bool {
        match self {
            LauncherPublished::Apps(layout) => layout.hole_contains(x, y),
            LauncherPublished::Wallpaper(layout) => layout.hole_contains(x, y),
        }
    }

    /// The page's whole drawn box (page-local, the strip's surface space).
    fn hole(&self) -> Rect {
        match self {
            LauncherPublished::Apps(layout) => layout.hole,
            LauncherPublished::Wallpaper(layout) => layout.hole,
        }
    }

    /// The routable slot under a point, whichever page published.
    fn slot_at(&self, x: f32, y: f32) -> Option<LauncherSlot> {
        match self {
            LauncherPublished::Apps(layout) => launcher_slot_in(layout, x, y),
            LauncherPublished::Wallpaper(layout) => layout.hit_at(x, y).map(launcher_item_slot),
        }
    }

    /// T10: whether the point lands on the carousel's field clear button.
    /// Only the wallpaper page has one (the app page's field routes
    /// nothing — the keyboard sits on the surface); a press there clears
    /// the query instead of meaning a row.
    fn clear_at(&self, x: f32, y: f32) -> bool {
        match self {
            LauncherPublished::Apps(_) => false,
            LauncherPublished::Wallpaper(layout) => layout
                .clear
                .is_some_and(|rect| crate::render::rect_contains(rect, x, y)),
        }
    }
}

/// F16 T5: the empty state's dir hint shortens `$HOME` to `~` (the
/// reference `Paths.shortenHome`'s reading). A path without the HOME
/// prefix passes through unchanged.
fn shorten_home(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    match std::env::var_os("HOME") {
        Some(home) => {
            let home = home.to_string_lossy().into_owned();
            text.strip_prefix(&home).map(|rest| format!("~{rest}")).unwrap_or(text)
        }
        None => text,
    }
}

/// F16 T4: one catalog entry as the painter's row — the name over its
/// `GenericName=` (absent draws a name-only row, never an invented
/// detail) and the raw `Icon=` value (the theme resolves at paint).
/// Pure so tests pin it without Wayland.
fn launcher_row_of(app: &crate::launcher_catalog::AppEntry) -> LauncherEntry {
    LauncherEntry {
        key: app.id.clone(),
        kind: crate::render::launcher::LauncherRowKind::App,
        name: app.name.clone(),
        detail: app.generic.clone().filter(|generic| !generic.is_empty()),
        icon: app.icon.clone(),
    }
}

/// F16 T4: whether a launcher keystroke must schedule a repaint. A key
/// that changed the query or the selection changed pixels (the typed
/// text, the caret, the ranked rows); Ignored and the closing outcomes
/// (Dismiss/Launch/PickWallpaper repaint through their own paths) do
/// not. Pure so the "a keystroke always marks the launcher surface
/// dirty" contract is pinned.
fn keystroke_dirties(outcome: &LauncherKeyOutcome) -> bool {
    *outcome == LauncherKeyOutcome::Changed
}

/// The slot under a point in one PUBLISHED page layout — pure so the
/// frame method and the offline rehearsals share it. Items first (the
/// mute icon rides inside its row's slider band), then the row slider.
fn panel_slot_in(layout: &ControlsLayout, x: f32, y: f32) -> Option<PanelSlot> {
    if let Some(item) = layout.hit_at(x, y) {
        return Some(PanelSlot::Item(item.target.clone()));
    }
    let slider = layout.slider_at(x, y)?;
    Some(PanelSlot::Slider(
        slider.kind,
        layout.slider_value_at(slider.kind, x, y)?,
    ))
}

/// F16 S7: the OSD panel's slider under a point in one PUBLISHED osd
/// layout — pure like `panel_slot_in`. No items: the panel's page is
/// only its two slider columns, and the fraction resolves down the
/// column (top = full) for press and drag steering alike.
fn osd_slot_in(layout: &ControlsLayout, x: f32, y: f32) -> Option<(SliderKind, f64)> {
    let slider = layout.slider_at(x, y)?;
    Some((slider.kind, layout.slider_value_at(slider.kind, x, y)?))
}

/// Whether an output-space `point` lies in the popout's shown box: the
/// box occupies `rail..depth` horizontally (it hangs OFF the rail, it is
/// never over it) and `from..to` vertically. Pure so tests pin it: a
/// pointer on the rail column must decide the rail item, never the box
/// (the reference `Bar.checkPopout` re-decides at every rail position).
pub fn popout_box_contains(span: frame::Span, rail: f32, point: (f32, f32)) -> bool {
    span != frame::Span::CLOSED
        && point.0 >= rail
        && point.0 <= span.depth
        && point.1 >= span.from
        && point.1 <= span.to
}

/// What one fetched DBusMenu layout meant for the open tray popout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayMenuAdoption {
    /// Stored: the popout can render it.
    Adopted,
    /// The layout has no visible row: never show an empty box.
    Empty,
    /// The popout switched away (or a different menu answered): drop it.
    Stale,
}

/// Whether a stored menu identity still matches the item's current one
/// (`None` = nothing stored yet, so anything may fill it).
fn tray_source_matches(stored: Option<(&str, &str)>, source: (&str, &str)) -> bool {
    stored.is_none_or(|stored| stored == source)
}

/// The S10 rule for one arriving layout: only the open popout's own menu
/// identity may fill it, and a layout with no visible row is never shown
/// (no menu, no popout). Pure so tests pin it.
pub(crate) fn tray_menu_adoption(
    is_current: bool,
    stored: Option<(&str, &str)>,
    source: (&str, &str),
    empty: bool,
) -> TrayMenuAdoption {
    if !is_current || !tray_source_matches(stored, source) {
        TrayMenuAdoption::Stale
    } else if empty {
        TrayMenuAdoption::Empty
    } else {
        TrayMenuAdoption::Adopted
    }
}

/// The tray-menu store: the layout one frame's tray-menu popout can
/// paint, with the identity it belongs to. Pure state (the drawers'
/// own pattern): the wiring feeds adoptions and clears, the draw reads
/// the paintable page. Kept out of [`DesktopFrame`] so the
/// hover → close → hover lifecycle stays unit-testable without
/// Wayland (S14).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrayMenuStore {
    /// The fetched tree the popout's rows render from.
    tree: Option<crate::menu::MenuTree>,
    /// The tray item key the stored tree belongs to (a switched popout
    /// never renders the previous item's menu).
    key: Option<String>,
    /// The `(service, menu path)` the stored tree came from: a tray item
    /// that re-registers its menu under the same key must refetch, and a
    /// late answer from the old menu is rejected (never stale rows).
    source: Option<(String, String)>,
    /// The menu view path: the ids of the opened submenu levels (the
    /// reference TrayMenu's StackView, as a plain id stack).
    path: Vec<u32>,
}

impl TrayMenuStore {
    /// Whether a stored layout belongs to `key`'s current menu identity
    /// (the wiring checks before re-requesting a fetch; a re-registered
    /// item under the same key refetches).
    pub fn is_stored(&self, key: &str, service: &str, path: &str) -> bool {
        self.key.as_deref() == Some(key)
            && tray_source_matches(
                self.source
                    .as_ref()
                    .map(|(s, p)| (s.as_str(), p.as_str())),
                (service, path),
            )
    }

    /// One arriving layout for the open tray popout: only the current
    /// popout's own menu identity may fill it, and a layout with no
    /// visible row is refused (never an empty box). Pure-decision input
    /// `is_current` rides the open popout's identity.
    pub fn adopt(
        &mut self,
        is_current: bool,
        key: &str,
        source: (&str, &str),
        tree: crate::menu::MenuTree,
    ) -> TrayMenuAdoption {
        let stored = self
            .source
            .as_ref()
            .map(|(service, path)| (service.as_str(), path.as_str()));
        let outcome = tray_menu_adoption(
            is_current,
            stored,
            source,
            render_popout::menu_rows(&tree, &[]).is_empty(),
        );
        if outcome != TrayMenuAdoption::Adopted {
            return outcome;
        }
        self.tree = Some(tree);
        self.key = Some(key.to_string());
        self.source = Some((source.0.to_string(), source.1.to_string()));
        self.path = Vec::new();
        TrayMenuAdoption::Adopted
    }

    /// Drops everything stored. Returns whether anything was stored (the
    /// caller's draw covers the repaint).
    ///
    /// S14: BOTH halves always run. The old `if a.take().is_some() ||
    /// b.take().is_some()` short-circuited whenever a tree was stored —
    /// the normal close after one successful hover — so the KEY survived
    /// the clear while the tree was dropped. `is_stored` then lied (the
    /// key matched; the source was `None`, which matches anything), the
    /// next hover routed no fetch, and the popout opened an EMPTY box
    /// with its readiness bit still set: "solo aparece 1 vez el hover".
    pub fn clear(&mut self) -> bool {
        let tree = self.tree.take();
        let key = self.key.take();
        self.source = None;
        self.path = Vec::new();
        tree.is_some() || key.is_some()
    }

    /// The page the popout can paint for `key`, or `None` — nothing
    /// stored yet, another identity (a switched popout never renders the
    /// previous item's menu), or no visible row at the view level (the
    /// S14 paintability gate: the popout is never an empty box).
    pub fn page(&self, key: &str) -> Option<render_popout::Content> {
        let tree = self.tree.as_ref()?;
        if self.key.as_deref() != Some(key)
            || render_popout::menu_rows(tree, &self.path).is_empty()
        {
            return None;
        }
        Some(render_popout::Content::Menu {
            tree: tree.clone(),
            path: self.path.clone(),
        })
    }

    /// The stored tree, cloned for the press decision (a submenu row's
    /// expansion resolves against the drawn tree).
    pub fn tree(&self) -> Option<crate::menu::MenuTree> {
        self.tree.clone()
    }

    /// Pushes a submenu level (a parent row's press). Returns whether
    /// the row actually opens a submenu in the stored tree (fail-closed:
    /// an unknown id decides nothing).
    pub fn open_level(&mut self, id: u32) -> bool {
        let Some(tree) = self.tree.as_ref() else {
            return false;
        };
        let opens = tree.find(id).is_some_and(|node| node.opens_submenu());
        if opens {
            self.path.push(id);
        }
        opens
    }

    /// Pops one submenu level (the Back row's press); a root view has
    /// nothing to pop.
    pub fn close_level(&mut self) -> bool {
        self.path.pop().is_some()
    }
}

/// F16 T3: one popout page press's slot. `Row` carries the drawn row's
/// own slot (device radio, menu leaf, Back); `Volume` is a slider press
/// with the groove fraction resolved from the published groove.
#[derive(Clone, Debug, PartialEq)]
pub enum PopoutSlot {
    Row(render_popout::Slot),
    Volume(f64),
}

/// The slot under a point in one PUBLISHED popout layout — pure so the
/// frame method and the offline rehearsals share it. Rows first (they
/// tile the page above the slider), then the slider band.
fn popout_slot_in(layout: &PopoutLayout, x: f32, y: f32) -> Option<PopoutSlot> {
    for row in &layout.rows {
        if crate::render::rect_contains(row.rect, x, y) {
            return Some(PopoutSlot::Row(row.slot.clone()));
        }
    }
    let (groove, band) = layout.slider.as_ref()?;
    if crate::render::rect_contains(*band, x, y) {
        let fraction = ((x - groove.0) / groove.2.max(1.0)).clamp(0.0, 1.0) as f64;
        return Some(PopoutSlot::Volume(fraction));
    }
    None
}

/// F16 S7: the drag fraction for one OSD slider at any pointer point —
/// the column's clamped fraction, band containment included. Steering
/// rides THIS (a drag that strays outside the panel still lands on the
/// column's ends), while presses ride [`osd_slot_in`] (they must be
/// inside to begin). Pure so tests pin the numbers without Wayland.
pub fn osd_drag_fraction(
    layout: &ControlsLayout,
    kind: SliderKind,
    x: f32,
    y: f32,
) -> Option<f64> {
    layout.slider_value_at(kind, x, y)
}

/// F15 T7: the controls page's strip-local placement for one shown left
/// span on a `rail`-wide rail: the page origin sits at the box's fixed
/// edge (the rail), y at the span's start; the shown box is the eased
/// wall minus the rail band. Pure so tests pin the placement contract
/// the page's pixels and its published hits share.
fn controls_page_placement(span: frame::Span, rail: f32) -> ((f32, f32), (f32, f32)) {
    ((rail, span.from), ((span.depth - rail).max(0.0), span.to - span.from))
}

/// F15 T7: the session page's strip-local placement for one shown right
/// span on a screen `width`, the strip's buffer origin already lifted
/// into device px: the page origin rides the box's moving inner wall
/// (the page's content rides the edge, the corner page's own
/// convention), y at the span's start. Pure.
fn session_page_placement(
    span: frame::Span,
    strip_origin: (i32, i32),
    screen_width: f32,
    scale: u32,
) -> ((f32, f32), (f32, f32)) {
    edge_page_placement(span, strip_origin, screen_width, scale)
}

/// F16 S7: the OSD panel's strip-local placement — the session page's
/// own convention (the content rides the edge inward, y at the span's
/// start), the panel's smaller box. Pure.
fn osd_page_placement(
    span: frame::Span,
    strip_origin: (i32, i32),
    screen_width: f32,
    scale: u32,
) -> ((f32, f32), (f32, f32)) {
    edge_page_placement(span, strip_origin, screen_width, scale)
}

/// The shared right-edge placement both right-edge pages speak.
fn edge_page_placement(
    span: frame::Span,
    strip_origin: (i32, i32),
    screen_width: f32,
    scale: u32,
) -> ((f32, f32), (f32, f32)) {
    let s = scale.max(1) as f32;
    let wall = screen_width - span.depth;
    (
        (
            wall - strip_origin.0 as f32 / s,
            span.from - strip_origin.1 as f32 / s,
        ),
        (span.depth.max(0.0), span.to - span.from),
    )
}

/// F15 T8: the launcher page's strip-local placement for one shown bottom
/// span on a screen `height`, the strip's buffer origin already in device
/// px: the page origin rides the box's moving top wall (the page's content
/// rides the rising box — the session page's own convention), x at the
/// span's start. Pure so tests pin the placement contract the page's
/// pixels and its published hits share.
fn launcher_page_placement(
    span: frame::Span,
    strip_origin: (i32, i32),
    screen_height: f32,
    scale: u32,
) -> ((f32, f32), (f32, f32)) {
    let s = scale.max(1) as f32;
    (
        (
            span.from - strip_origin.0 as f32 / s,
            screen_height - span.depth - strip_origin.1 as f32 / s,
        ),
        ((span.to - span.from).max(0.0), span.depth.max(0.0)),
    )
}

/// F15 T8: the rounded shown-box path for the BOTTOM drawer's clip mask —
/// [`shown_box_path`] mirrored: rounded along the box's TOP wall (the
/// launcher's own radius), square at the screen's bottom edge, local to
/// this module like every other painting helper.
fn shown_box_path_top_rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.max(0.0).min(w * 0.5).min(h * 0.5);
    const K: f32 = 0.552_284_75;
    let mut pb = tiny_skia::PathBuilder::new();
    if r <= 0.01 {
        let rect = tiny_skia::Rect::from_xywh(x, y, w, h)?;
        pb.push_rect(rect);
        return pb.finish();
    }
    let k = r * (1.0 - K);
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - k, y, x + w, y + k, x + w, y + r);
    pb.line_to(x + w, y + h);
    pb.line_to(x, y + h);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + k, x + k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// F16 T4: translates a page-local painted launcher layout (the scratch's
/// origin) into strip-local coordinates. Pure.
fn translate_launcher_layout(layout: &LauncherLayout, origin: (f32, f32)) -> LauncherLayout {
    let off = |r: Rect| (r.0 + origin.0, r.1 + origin.1, r.2, r.3);
    LauncherLayout {
        hole: off(layout.hole),
        items: layout
            .items
            .iter()
            .map(|item| LauncherItem {
                rect: off(item.rect),
                target: item.target.clone(),
                row: item.row,
            })
            .collect(),
        field: off(layout.field),
    }
}

fn paint_launcher_page(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    page: &LauncherPage,
    config: &BarConfig,
    origin: (f32, f32),
    shown: (f32, f32),
    radius: f32,
    scale: f32,
) -> Option<LauncherLayout> {
    if shown.0 <= 0.0 || shown.1 <= 0.0 {
        return None;
    }
    let page_h = launcher::measured_height(launcher::rows_shown(page));
    if page_h <= 0.0 {
        return None;
    }
    let mut page_canvas = tiny_skia::Pixmap::new(
        (launcher::WIDTH * scale).ceil() as u32,
        (page_h * scale).ceil() as u32,
    )?;
    let layout = launcher::paint_launcher(&mut page_canvas, engine, page, config, scale);
    // The shown-box mask: rounded at the box's top wall, square at the
    // screen edge, at the page's strip-local origin.
    let mut mask = tiny_skia::Mask::new(pixmap.width(), pixmap.height())?;
    let path = shown_box_path_top_rounded(
        origin.0 * scale,
        origin.1 * scale,
        shown.0 * scale,
        shown.1 * scale,
        radius * scale,
    )?;
    mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
    pixmap.draw_pixmap(
        (origin.0 * scale).round() as i32,
        (origin.1 * scale).round() as i32,
        page_canvas.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        Some(&mask),
    );
    Some(translate_launcher_layout(&layout, origin))
}

/// F16 T5: translates the carousel's page-local layout into strip-local
/// coordinates (the launcher page's own convention). Pure.
fn translate_wallpaper_layout(layout: &WallpaperLayout, origin: (f32, f32)) -> WallpaperLayout {
    let off = |r: Rect| (r.0 + origin.0, r.1 + origin.1, r.2, r.3);
    WallpaperLayout {
        hole: off(layout.hole),
        items: layout
            .items
            .iter()
            .map(|item| LauncherItem {
                rect: off(item.rect),
                target: item.target.clone(),
                row: item.row,
            })
            .collect(),
        field: off(layout.field),
        clear: layout.clear.map(off),
    }
}

/// F16 T5 (S6): the `>wallpaper` carousel's scratch-and-mask paint into a
/// strip pixmap — the launcher page's convention over the carousel's own
/// measured box. `None` with nothing shown or any allocation failed.
#[allow(clippy::too_many_arguments)]
fn paint_wallpaper_page(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    page: &WallpaperPage,
    config: &BarConfig,
    origin: (f32, f32),
    shown: (f32, f32),
    radius: f32,
    scale: f32,
) -> Option<WallpaperLayout> {
    if shown.0 <= 0.0 || shown.1 <= 0.0 || page.width <= 0.0 {
        return None;
    }
    let page_h = launcher::measured_wallpaper_height();
    let mut page_canvas = tiny_skia::Pixmap::new(
        (page.width * scale).ceil() as u32,
        (page_h * scale).ceil() as u32,
    )?;
    let layout = launcher::paint_wallpaper(&mut page_canvas, engine, page, config, scale);
    let mut mask = tiny_skia::Mask::new(pixmap.width(), pixmap.height())?;
    let path = shown_box_path_top_rounded(
        origin.0 * scale,
        origin.1 * scale,
        shown.0 * scale,
        shown.1 * scale,
        radius * scale,
    )?;
    mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
    pixmap.draw_pixmap(
        (origin.0 * scale).round() as i32,
        (origin.1 * scale).round() as i32,
        page_canvas.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        Some(&mask),
    );
    Some(translate_wallpaper_layout(&layout, origin))
}

/// F16 T4/T5: paints the launcher page for `snapshot` onto the launcher
/// surface's full-output canvas, laid out from the SURFACE's own configured
/// `screen` (a configure may arrive before the frame's output update, so the
/// frame's screen can be stale: the page must stay on-canvas either way).
/// Returns exactly the hit-test layout it painted, `None` when nothing was
/// shown or any allocation failed (fail closed: the caller publishes only
/// what this returns).
#[allow(clippy::too_many_arguments)]
fn paint_launcher_page_at(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    config: &BarConfig,
    snapshot: &LauncherSnapshot,
    screen: (u32, u32),
    sizes: &DrawerSizes,
    drawers: &DrawerState,
    scale: u32,
) -> Option<LauncherPublished> {
    let desktop = &config.document.desktop;
    let spans = drawer::frame_spans(desktop, screen, sizes, drawers)?;
    if spans.bottom == frame::Span::CLOSED {
        return None;
    }
    let (origin, shown) =
        launcher_page_placement(spans.bottom, (0, 0), screen.1 as f32, scale);
    if shown.0 <= 0.0 || shown.1 <= 0.0 {
        return None;
    }
    match snapshot {
        LauncherSnapshot::Apps { .. } => paint_launcher_page(
            pixmap,
            engine,
            &snapshot.page(),
            config,
            origin,
            shown,
            spans.bottom_radius,
            scale.max(1) as f32,
        )
        .map(LauncherPublished::Apps),
        LauncherSnapshot::Wallpaper { entries, query, selected, width, dir } => {
            let page = WallpaperPage {
                entries,
                query,
                selected: *selected,
                width: *width,
                dir,
            };
            paint_wallpaper_page(
                pixmap,
                engine,
                &page,
                config,
                origin,
                shown,
                spans.bottom_radius,
                scale.max(1) as f32,
            )
            .map(LauncherPublished::Wallpaper)
        }
    }
}

/// F16 T3: paints the popout page into a strip pixmap — the edge pages'
/// scratch-and-mask convention: the page lands on a scratch at its
/// measured box, composites masked to the eased shown box, and the
/// published layout comes back already strip-local. `None` with nothing
/// shown or any allocation failed — fail-closed: the caller publishes
/// only what this returns.
#[allow(clippy::too_many_arguments)]
fn paint_popout_page(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    content: &render_popout::Content,
    config: &BarConfig,
    origin: (f32, f32),
    shown: (f32, f32),
    scale: f32,
    opacity: f32,
) -> Option<PopoutLayout> {
    if shown.0 <= 0.0 || shown.1 <= 0.0 || opacity <= 0.0 {
        return None;
    }
    let (page_w, page_h) = render_popout::page_size(content);
    if page_w <= 0.0 || page_h <= 0.0 {
        return None;
    }
    let mut page = tiny_skia::Pixmap::new(
        (page_w * scale).ceil() as u32,
        (page_h * scale).ceil() as u32,
    )?;
    let layout = render_popout::paint_popout(&mut page, engine, content, config, scale);
    // The shown-box mask: the same rounded clip paint_controls would
    // draw through, at the page's strip-local origin.
    let radius = config.document.desktop.frame.drawer_radius as f32 * scale;
    let mut mask = tiny_skia::Mask::new(pixmap.width(), pixmap.height())?;
    let path = shown_box_path(
        origin.0 * scale,
        origin.1 * scale,
        shown.0 * scale,
        shown.1 * scale,
        radius,
    )?;
    mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
    pixmap.draw_pixmap(
        (origin.0 * scale).round() as i32,
        (origin.1 * scale).round() as i32,
        page.as_ref(),
        &tiny_skia::PixmapPaint {
            opacity: opacity.clamp(0.0, 1.0),
            ..Default::default()
        },
        tiny_skia::Transform::identity(),
        Some(&mask),
    );
    Some(translate_popout_layout(&layout, origin))
}

/// F16 T3: translates a page-local painted popout layout (the scratch's
/// origin) into strip-local coordinates. Pure.
fn translate_popout_layout(layout: &PopoutLayout, origin: (f32, f32)) -> PopoutLayout {
    let off = |r: Rect| (r.0 + origin.0, r.1 + origin.1, r.2, r.3);
    PopoutLayout {
        rows: layout
            .rows
            .iter()
            .map(|row: &PopoutRow| PopoutRow { rect: off(row.rect), slot: row.slot.clone() })
            .collect(),
        slider: layout.slider.map(|(groove, band)| (off(groove), off(band))),
    }
}

/// F15 T7: paints one edge page (the controls beside the bar, the
/// session on the right edge) into a strip pixmap. paint_controls clips
/// pages from their top row, and these boxes ride
/// mid-edge, so the full page lands on a scratch at its measured box
/// first; the scratch then composites onto the strip masked to the
/// eased shown box — the same rounded clip the direct pages (the
/// dashboard, the corner) draw through. Returns the page's strip-local
/// hit layout (the scratch's page-local layout translated to the
/// origin), `None` with nothing shown or any allocation failed —
/// fail-closed: the caller publishes only what this returns.
fn paint_edge_page(
    pixmap: &mut tiny_skia::Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    config: &BarConfig,
    panel: Panel,
    origin: (f32, f32),
    shown: (f32, f32),
    page_size: (f32, f32),
    scale: f32,
) -> Option<ControlsLayout> {
    if shown.0 <= 0.0 || shown.1 <= 0.0 || page_size.0 <= 0.0 || page_size.1 <= 0.0 {
        return None;
    }
    let mut page = tiny_skia::Pixmap::new(
        (page_size.0 * scale).ceil() as u32,
        (page_size.1 * scale).ceil() as u32,
    )?;
    let layout = controls::paint_controls(
        &mut page,
        engine,
        model,
        config,
        panel,
        PanelHole::full(page_size.0, page_size.1),
        scale,
    );
    // The shown-box mask: the same rounded clip paint_controls would
    // draw through, at the page's strip-local origin.
    let radius = config.document.desktop.frame.drawer_radius as f32 * scale;
    let mut mask = tiny_skia::Mask::new(pixmap.width(), pixmap.height())?;
    let path = shown_box_path(
        origin.0 * scale,
        origin.1 * scale,
        shown.0 * scale,
        shown.1 * scale,
        radius,
    )?;
    mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
    pixmap.draw_pixmap(
        (origin.0 * scale).round() as i32,
        (origin.1 * scale).round() as i32,
        page.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        Some(&mask),
    );
    Some(translate_layout(&layout, origin))
}

/// F15 T7: the rounded shown-box path for an edge page's clip mask —
/// the dashboard's `box_path` convention (r clamped into the box,
/// straight walls at r 0), local to this module like every other
/// painting helper.
fn shown_box_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = r.max(0.0).min(w * 0.5).min(h * 0.5);
    const K: f32 = 0.552_284_75;
    let mut pb = tiny_skia::PathBuilder::new();
    if r <= 0.01 {
        let rect = tiny_skia::Rect::from_xywh(x, y, w, h)?;
        pb.push_rect(rect);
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

/// F15 T7: translates a page-local painted layout (the scratch's
/// origin) into strip-local coordinates. Pure.
fn translate_layout(layout: &ControlsLayout, origin: (f32, f32)) -> ControlsLayout {
    let off = |r: Rect| (r.0 + origin.0, r.1 + origin.1, r.2, r.3);
    ControlsLayout {
        hole: off(layout.hole),
        items: layout
            .items
            .iter()
            .map(|item| controls::ControlItem { rect: off(item.rect), target: item.target.clone() })
            .collect(),
        cards: layout
            .cards
            .iter()
            .map(|card| controls::ControlCard { name: card.name, rect: off(card.rect) })
            .collect(),
        sliders: layout
            .sliders
            .iter()
            .map(|slider| controls::ControlSlider {
                groove: off(slider.groove),
                band: off(slider.band),
                kind: slider.kind,
                vertical: slider.vertical,
            })
            .collect(),
    }
}

/// The post-reload verdict for the left edge's PUBLISHED rail hits: do
/// they still describe what a click hits? The layout came from the
/// PREVIOUS commit, so it holds only while the left edge kept its
/// surface, its input rects and its ability to redraw. A retired or
/// recreated rail, moved rail input rects, or a strip parked by a
/// failed pool growth blind the old layout (fail-closed): a parked
/// strip's pixels froze while the shell's scale, the plan and the
/// pending input region moved on, and identical input rects do not
/// save them — only an unchanged, live, unparked strip holds.
fn rail_hits_hold_after_reload(
    strip_before: bool,
    strip_after: bool,
    inputs_before: &[(i32, i32, i32, i32)],
    inputs_after: &[(i32, i32, i32, i32)],
    parked: bool,
) -> bool {
    strip_before && strip_after && !parked && inputs_before == inputs_after
}

/// One strip draw's end state — the evidence the rail-hits policy acts
/// on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripDrawOutcome {
    /// Buffer attached and committed: pixels and input region agree.
    Committed,
    /// A draw step failed: the strip parked, its pixels are stale.
    Failed,
    /// Nothing was attempted (strip absent or not ready yet).
    Skipped,
}

/// A strip event that can change the rail's published hit-test layout.
#[derive(Clone, Debug)]
pub enum RailHitsEvent {
    /// A left-strip draw committed: publish exactly what was painted.
    Committed(RailLayout),
    /// A left-strip draw failed: invalidate. The input region may
    /// already carry the new plan while the pixels do not, so a stale
    /// layout must never route.
    DrawFailed,
    /// The rail strip unmapped — retired by a re-plan, hidden with the
    /// profile, or the whole frame dropped: no live surface, no hits.
    Unmapped,
    /// Another edge drew, or the left strip skipped: no new evidence.
    Other,
}

/// Per-strip redraw lifecycle: the ack gate plus the dirty flag.
///
/// Wayland order a strip cares about: the client commits (with or
/// without a buffer), the compositor configures, sctk acks and delivers
/// (the bar's convention), and only then may the next buffer attach.
/// Global data changes (workspaces, tray) arrive between events and
/// only mark the surface dirty; the shell's draw sweep consumes it. The
/// clock tick arrives through the narrower [`mark_clock_only`](StripLifecycle::mark_clock_only)
/// (T10): the rail's time string is the only pending evidence, so its
/// draw may damage just the clock box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StripLifecycle {
    configured: bool,
    dirty: bool,
    /// A buffer allocation or attach failed: the strip stays parked so
    /// the dirty sweep cannot retry endlessly; only a re-plan revives it.
    failed: bool,
    /// The only pending redraw evidence is a clock refresh (the rail's
    /// time string): the draw may damage just the clock box. Any
    /// coarser mark clears it; the drawn commit consumes it.
    clock_only: bool,
}

impl StripLifecycle {
    /// Unmapped strip: nothing configured, nothing owed.
    pub fn new() -> Self {
        Self::default()
    }

    /// The strip was (re)committed and now awaits its configure.
    pub fn on_request(&mut self) {
        self.dirty = true;
        self.clock_only = false;
    }

    /// The configure landed (sctk acked before delivering): a draw is
    /// owed. Also covers a configure for a strip that had no outstanding
    /// request (the compositor re-configured a mapped surface). A
    /// configure usually rides a geometry change: the pending redraw
    /// covers the strip, not just the clock.
    pub fn on_configure(&mut self) {
        self.configured = true;
        self.clock_only = false;
    }

    /// A mapped strip owes a redraw (model/config change) — no new ack
    /// is needed to attach the next same-size buffer.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
        self.clock_only = false;
    }

    /// A clock refresh is the ONLY pending evidence: the rail's time
    /// string changed, nothing else (T10). Narrower than
    /// [`mark_dirty`](Self::mark_dirty) — the draw may damage just the
    /// clock box. While a coarser mark is already pending it claims
    /// nothing: that redraw stays full (never under-damage).
    pub fn mark_clock_only(&mut self) {
        if !self.dirty {
            self.clock_only = true;
        }
        self.dirty = true;
    }

    /// Whether the pending redraw may damage only the clock box: a
    /// clock-only mark is pending and nothing coarser since.
    pub fn clock_only_draw(&self) -> bool {
        self.dirty && self.clock_only
    }

    /// The strip's frame was attached and committed.
    pub fn drawn(&mut self) {
        self.dirty = false;
        self.clock_only = false;
    }

    /// A buffer may attach now: the configure landed and a frame is owed.
    pub fn ready(&self) -> bool {
        self.configured && self.dirty && !self.failed
    }

    /// The strip can carry pixels right now: configured and not parked by
    /// an allocation/attach failure. Unlike [`ready`](Self::ready) this
    /// does not require a pending redraw — a painted strip that owes
    /// nothing is still paintable, and it may keep the keyboard.
    pub fn paintable(&self) -> bool {
        self.configured && !self.failed
    }

    /// An allocation/attach failure parks the strip until a re-plan.
    pub fn on_allocation_failure(&mut self) {
        self.failed = true;
        self.dirty = false;
        self.clock_only = false;
    }

    /// A re-plan raised this strip's pool capacity (or recreated it):
    /// clear the failure latch, one redraw.
    pub fn reset_for_replan(&mut self) {
        self.failed = false;
        self.dirty = true;
        self.clock_only = false;
    }
}

/// T10: a clock refresh dirties ONLY the rail strip's lifecycle — the
/// clock lives on the left edge and no other strip's pixels depend on a
/// time string. Pure over the lifecycle array so tests pin the exact
/// scope (the other strips stay byte-untouched) without Wayland.
fn mark_clock_strip_lifecycles(lifecycle: &mut [StripLifecycle; 4]) {
    for (index, edge) in EDGES.iter().enumerate() {
        if *edge == Edge::Left {
            lifecycle[index].mark_clock_only();
        }
    }
}

// ---------------------------------------------------------------------------
// The live surface set (composed from the policies above; its Wayland
// interactions follow the bar/banner/OSD conventions and are exercised on
// a real seat, like the rest of the shell's surface code).
// ---------------------------------------------------------------------------

/// One mapped strip surface: the layer surface, its pool and its input
/// region (kept alive — `Region` destroys the wl_region on drop, the way
/// the OSD keeps its empty region settable).
struct Strip {
    edge: Edge,
    layer: LayerSurface,
    pool: SlotPool,
    /// The interactive area, surface-local (recreated when the plan
    /// changes). `None` never routes pointer events.
    region: Option<Region>,
    /// The placement request currently asserted on the surface.
    placement: Placement,
    /// S27: the buffer the strip last committed (its slot returns to the
    /// pool's freelist once released, and the next draw paints into it
    /// instead of allocating a fresh slot every frame).
    canvas: Option<Buffer>,
    /// S27: the retained buffer's pixel size (a resize retires it).
    canvas_size: (i32, i32),
}

/// A desktop strip's frame callback rides sctk's `FrameCallbackData`
/// (S27 pacing): the shell's `CompositorHandler::frame` finds the strip
/// by surface and releases its commit gate.

/// The union of two ticks' span boxes for one edge (S27): the damage
/// band of a pure animation tick, in logical screen px. The boxes are
/// the drawer bodies the edge's strip paints (left: controls + popout;
/// top: dashboard + the notification corner hanging off the top-right;
/// right: session + OSD; bottom: launcher); `None` when neither tick
/// paints that edge (a narrow damage stands in at the draw).
fn spans_band(
    prev: &drawer::DrawerSpans,
    cur: &drawer::DrawerSpans,
    edge: Edge,
    screen: (u32, u32),
) -> Option<PixelRect> {
    let w = screen.0.max(1) as f32;
    let h = screen.1.max(1) as f32;
    let mut rects: Vec<PixelRect> = Vec::new();
    let mut push_span = |rects: &mut Vec<PixelRect>, span: frame::Span, on: Edge| {
        if span == frame::Span::CLOSED {
            return;
        }
        let (x, y, bw, bh) = match on {
            Edge::Left => (0.0, span.from, span.depth, span.to - span.from),
            Edge::Top => (span.from, 0.0, span.to - span.from, span.depth),
            Edge::Right => (w - span.depth, span.from, span.depth, span.to - span.from),
            Edge::Bottom => (span.from, h - span.depth, span.to - span.from, span.depth),
        };
        if bw > 0.5 && bh > 0.5 {
            rects.push(PixelRect {
                x: x.floor() as i32,
                y: y.floor() as i32,
                width: bw.ceil() as u32,
                height: bh.ceil() as u32,
            });
        }
    };
    for spans in [prev, cur] {
        match edge {
            Edge::Left => {
                push_span(&mut rects, spans.left, edge);
                push_span(&mut rects, spans.popout, edge);
            }
            Edge::Top => {
                push_span(&mut rects, spans.top, edge);
                if spans.corner.0 > 0.5 && spans.corner.1 > 0.5 {
                    rects.push(PixelRect {
                        x: (w - spans.corner.0).floor() as i32,
                        y: 0,
                        width: spans.corner.0.ceil() as u32,
                        height: spans.corner.1.ceil() as u32,
                    });
                }
            }
            Edge::Right => {
                push_span(&mut rects, spans.right, edge);
                push_span(&mut rects, spans.osd, edge);
            }
            Edge::Bottom => push_span(&mut rects, spans.bottom, edge),
        }
    }
    let mut iter = rects.iter().copied();
    let Some(first) = iter.next() else {
        return None;
    };
    let mut acc = first;
    for rect in iter {
        let x0 = acc.x.min(rect.x);
        let y0 = acc.y.min(rect.y);
        let x1 = (acc.x + acc.width as i32).max(rect.x + rect.width as i32);
        let y1 = (acc.y + acc.height as i32).max(rect.y + rect.height as i32);
        acc = PixelRect { x: x0, y: y0, width: (x1 - x0) as u32, height: (y1 - y0) as u32 };
    }
    Some(acc)
}

/// Lifts a logical rect into device px and grows it by `reach` on every
/// side (the shadow rings hug the span boxes).
fn grow_rect_device(rect: PixelRect, scale: u32, reach: f32) -> PixelRect {
    let scale = scale.max(1) as f32;
    let x = rect.x as f32 * scale;
    let y = rect.y as f32 * scale;
    let w = rect.width as f32 * scale;
    let h = rect.height as f32 * scale;
    PixelRect {
        x: (x - reach).floor().max(0.0) as i32,
        y: (y - reach).floor().max(0.0) as i32,
        width: (w + 2.0 * reach).ceil() as u32,
        height: (h + 2.0 * reach).ceil() as u32,
    }
}

/// The framed desktop of one output: the rail strip plus the three frame
/// strips, their shared plan and the rail's hit-test layout. Created by
/// the shell instead of a horizontal bar whenever `desktop.enabled` —
/// the horizontal path is untouched otherwise.
pub struct DesktopFrame {
    output: Option<wl_output::WlOutput>,
    output_name: Option<String>,
    /// Logical screen size (last known; configure adoption corrects it).
    screen: (u32, u32),
    scale: u32,
    /// Logical geometry: placement, zones and input rects.
    logical: FrameGeometry,
    plan: FramePlan,
    /// Painting space: [`device_geometry`] + [`scale_plan`], exactly what
    /// `paint_strip` and the strip pixmaps speak.
    device: FrameGeometry,
    device_plan: FramePlan,
    /// One optional surface per [`EDGES`] slot; `None` = empty strip or
    /// failed setup (that edge simply never maps).
    strips: [Option<Strip>; 4],
    lifecycle: [StripLifecycle; 4],
    /// The rail's hit-test layout of the last drawn frame (rail-local
    /// logical px, the surface origin being the screen's top-left) —
    /// exposed for the routing unit via [`DesktopFrame::rail_layout`].
    rail_layout: Option<RailLayout>,
    /// This output's drawer state (T5): the model the next main.rs slice
    /// drives with edge/hover/IPC events and animation ticks, applied to
    /// the geometry by [`DesktopFrame::apply_drawers`].
    drawers: DrawerState,
    /// The measured drawer boxes the spans are computed from —
    /// re-measured from the output's content on every
    /// [`DesktopFrame::draw`] (T5 S3); the pinned boot box rules until
    /// the first draw.
    drawer_sizes: DrawerSizes,
    /// The drawer hit the pointer last routed on this frame (T5) — the
    /// routing memory the next enter/motion/leave decides against.
    pointer_hit: Option<DrawerHit>,
    /// F15 T6: the drawer's chosen tab, per output — the reference's
    /// drawer component keeps its page alive across open/close.
    dash_tab: DashTab,
    /// F15 T6: the dashboard's PUBLISHED hit-test layout of the last
    /// committed top-strip draw (strip-local logical px) — the rail's
    /// fail-closed publish rule applied to the page.
    dash_layout: Option<DashLayout>,
    /// F15 T7: the three panels' PUBLISHED hit-test layouts of the last
    /// committed draws of their own strips (strip-local logical px) —
    /// the same fail-closed publish rule, one layout per strip: the
    /// controls page on the left, the notification corner on the top,
    /// the session page on the right.
    controls_layout: Option<ControlsLayout>,
    notes_layout: Option<ControlsLayout>,
    session_layout: Option<ControlsLayout>,
    /// F17 T14 (S19): the toast stack's PUBLISHED press layout of the
    /// last committed top-strip draw — `(notification id, card rect)`
    /// pairs, strip-local, the pages' own fail-closed rule. The corner's
    /// other tenant: when the toasts paint, the center page's layout
    /// publishes NOTHING (one corner owner at every instant).
    toast_hits: Option<Vec<(u32, (f32, f32, f32, f32))>>,
    /// F16 S7: the OSD page's PUBLISHED hit layout of the last committed
    /// right-strip draw — the session layout's own fail-closed rule; the
    /// two never publish together (the panel yields to the session).
    osd_layout: Option<ControlsLayout>,
    /// F16 T3 (S1): the popout page's PUBLISHED hit layout of the last
    /// committed left-strip draw — the pages' own fail-closed rule; the
    /// controls page and the popout never publish together (the popout
    /// yields to the controls drawer).
    popout_layout: Option<PopoutLayout>,
    /// S14: the tray-menu store — the fetched layout the popout can
    /// paint, with the identity (key, service/path) and the open
    /// submenu levels it belongs to.
    tray_menu: TrayMenuStore,
    /// A menu-less tray item's hover tip (F17 T6 S6): the key it belongs
    /// to and the SNI Title the wiring resolved at focus time.
    tray_tip_key: Option<String>,
    tray_tip_title: String,
    /// F16 S9: the page currently painted and the one it replaced while
    /// the content cross-fade runs (the reference Loaders' opacity
    /// transitions). Both are content snapshots, not live state.
    popout_shown: Option<render_popout::Content>,
    popout_outgoing: Option<render_popout::Content>,
    /// The popout identity the snapshots belong to: a real switch starts
    /// the cross-fade, a data update of the same page never does.
    popout_page: Option<crate::desktop::popout::Popout>,
    /// S27: the monotone geometry union of the current animation
    /// episode (`None` while settled — the exact shown spans ride).
    geometry_latch: Option<drawer::DrawerSpans>,
    /// S27 diagnosis: the live model's toast row count, latched by draw.
    model_toast_rows: usize,
    /// S27 diagnosis: the `now` the last draw ran with.
    last_draw_now: std::time::Duration,
    /// S27: the spans whose pixels each strip's last COMMIT encoded —
    /// the damage banding's per-strip baseline. A strip held by its
    /// frame gate repaints, on release, from ITS OWN baseline, so the
    /// band covers every tick it skipped (the global last-sweep spans
    /// live in [`Self::last_swept_spans`]).
    painted_spans: [Option<drawer::DrawerSpans>; 4],
    /// S27: the spans of the last sweep (committed or held) — the
    /// per-tick span-motion marking's baseline.
    last_swept_spans: Option<drawer::DrawerSpans>,
    /// S27: the session-scrim fraction the last committed draw encoded;
    /// a change repaints the strip (the alpha animates everywhere).
    painted_scrim: f32,
    /// S27: the committed buffer size per `[EDGES]` slot — an arm or
    /// settle resize repaints the whole strip (its static pixels moved).
    painted_buffers: [(u32, u32); 4],
    /// S27: a data-driven repaint is owed full-strip damage (any static
    /// band pixel may have changed; the band cannot know which).
    pending_full_damage: bool,
    /// S27: per-strip frame callbacks in flight — a strip whose previous
    /// buffer is not yet released holds its dirty flag for the callback
    /// instead of committing again (one commit per compositor frame).
    strip_frame_pending: [bool; 4],
    /// S27: when each strip's gate armed — a callback starved past
    /// [`FRAME_GATE_MAX_WAIT`] releases locally, so an idle compositor
    /// that cycles frames only on damage cannot deadlock a leg
    /// (measured: headless sway sent no done for 674 ms mid-leg).
    strip_frame_armed: [Option<std::time::Instant>; 4],
    /// F16 T3: the popout half of the pointer-routing memory — the hit
    /// the last left-strip motion routed (the drawer router's own rule,
    /// mirrored).
    popout_hit: Option<PopoutPointerHit>,
    /// F15 T8: the launcher page's live typed state (F16 T4) — the F12
    /// catalog the shared ranker runs over, the query/selection model and
    /// the mapped ranked rows the painter renders — plus the PUBLISHED
    /// hit-test layout of the last committed launcher-surface draw
    /// (output-local logical px, the surface being the whole output), the
    /// same fail-closed publish rule as every page. `launcher_dirty` is
    /// the launcher surface's repaint request: a keystroke, a hover
    /// selection, a landed scan or thumbnail all mark it, and the shell
    /// draws the surface on the next drive.
    launcher_catalog: Catalog,
    launcher_input: LauncherInput,
    launcher_rows: Vec<LauncherEntry>,
    launcher_dirty: bool,
    launcher_layout: Option<LauncherPublished>,
    /// F16 T5 (S6): the carousel's bounded thumbnail cache (decoded
    /// pixmaps Arc-cloned into every draw, undecodable paths keeping the
    /// placeholder, in-flight marks for dedupe). Clears with the drawer
    /// (the idle-memory rule); its eviction never drops a wanted thumb.
    wallpaper_cache: ThumbCache,
    /// S15b: the carousel wheel's step accumulator — one step per notch;
    /// a touchpad's pixel deltas ride the same budget (no runaway).
    wallpaper_wheel: WheelSteps,
    /// The scan state: requested-but-unfulfilled dir, and the dir the
    /// current listing came from (one scan per drawer session; a config
    /// change mid-session re-requests).
    wallpaper_scan_requested: Option<PathBuf>,
    wallpaper_scan_have: Option<PathBuf>,
    /// Cloned handle so surfaces and input regions can be (re)built on
    /// demand, like the shell keeps one for the tray menu popup.
    compositor: CompositorState,
}

impl DesktopFrame {
    /// Creates and requests the output's strip surfaces. Every non-empty
    /// strip commits once without a buffer; the compositor answers with a
    /// configure and [`DesktopFrame::configure`] draws from there. A
    /// disabled or degenerate profile maps nothing (an inert frame).
    #[allow(clippy::too_many_arguments)]
    pub fn new<D>(
        compositor: &CompositorState,
        layer_shell: &LayerShell,
        shm: &Shm,
        qh: &QueueHandle<D>,
        output: Option<wl_output::WlOutput>,
        output_name: Option<String>,
        screen: (u32, u32),
        scale: u32,
        config: &BarConfig,
    ) -> Self
    where
        D: Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        let scale = scale.max(1);
        let desktop = &config.document.desktop;
        let geometries = match (
            FrameGeometry::from_config(desktop, screen.0, screen.1),
            device_geometry(desktop, screen, scale),
        ) {
            (Some(logical), Some(device)) => (logical, device),
            // Disabled profile or degenerate screen: an inert frame.
            _ => {
                return Self {
                    output,
                    output_name,
                    screen,
                    scale,
                    logical: inert_geometry(),
                    plan: inert_plan(),
                    device: inert_geometry(),
                    device_plan: inert_plan(),
                    strips: Default::default(),
                    lifecycle: Default::default(),
                    rail_layout: None,
                    drawers: DrawerState::new(desktop.motion.clone()),
                    // Boot at the pinned reference boxes; every draw
                    // re-measures from the output's content.
                    drawer_sizes: DrawerSizes::reference(),
                    pointer_hit: None,
                    dash_tab: DashTab::Dashboard,
                    dash_layout: None,
                    controls_layout: None,
                    notes_layout: None,
                    toast_hits: None,
                    session_layout: None,
                    osd_layout: None,
                    popout_layout: None,
                    tray_menu: TrayMenuStore::default(),
                    tray_tip_key: None,
                    tray_tip_title: String::new(),
                    popout_shown: None,
                    popout_outgoing: None,
                    popout_page: None,
                    geometry_latch: None,
                    model_toast_rows: 0,
                    last_draw_now: std::time::Duration::ZERO,
                    painted_spans: [None; 4],
                    last_swept_spans: None,
                    painted_scrim: 0.0,
                    painted_buffers: [(0, 0); 4],
                    pending_full_damage: true,
                    strip_frame_pending: [false; 4],
                    strip_frame_armed: [None; 4],
                    popout_hit: None,
                    launcher_catalog: Catalog { entries: Vec::new() },
                    launcher_input: LauncherInput::fresh(),
                    launcher_rows: Vec::new(),
                    launcher_dirty: false,
                    launcher_layout: None,
                    wallpaper_cache: ThumbCache::new(),
                    wallpaper_wheel: WheelSteps::default(),
                    wallpaper_scan_requested: None,
                    wallpaper_scan_have: None,
                    compositor: compositor.clone(),
                };
            }
        };
        let (logical, device) = geometries;
        let plan = logical.plan();
        let device_plan = scale_plan(&plan, scale);
        let zones = exclusive_zones(logical.reservations());
        let mut frame = Self {
            output,
            output_name,
            screen,
            scale,
            logical,
            plan,
            device,
            device_plan,
            strips: Default::default(),
            lifecycle: Default::default(),
            rail_layout: None,
            drawers: DrawerState::new(desktop.motion.clone()),
            // Boot at the pinned reference boxes; every draw
            // re-measures from the output's content.
            drawer_sizes: DrawerSizes::reference(),
            pointer_hit: None,
            dash_tab: DashTab::Dashboard,
            dash_layout: None,
            controls_layout: None,
            notes_layout: None,
            toast_hits: None,
            session_layout: None,
            osd_layout: None,
            popout_layout: None,
            tray_menu: TrayMenuStore::default(),
            tray_tip_key: None,
            tray_tip_title: String::new(),
            popout_shown: None,
            popout_outgoing: None,
            popout_page: None,
            geometry_latch: None,
            model_toast_rows: 0,
            last_draw_now: std::time::Duration::ZERO,
            painted_spans: [None; 4],
            last_swept_spans: None,
            painted_scrim: 0.0,
            painted_buffers: [(0, 0); 4],
            pending_full_damage: true,
            strip_frame_pending: [false; 4],
            strip_frame_armed: [None; 4],
            popout_hit: None,
            launcher_catalog: Catalog { entries: Vec::new() },
            launcher_input: LauncherInput::fresh(),
            launcher_rows: Vec::new(),
            launcher_dirty: false,
            launcher_layout: None,
            wallpaper_cache: ThumbCache::new(),
            wallpaper_wheel: WheelSteps::default(),
            wallpaper_scan_requested: None,
            wallpaper_scan_have: None,
            compositor: compositor.clone(),
        };
        for index in 0..EDGES.len() {
            let edge = EDGES[index];
            let strip_plan = plan_edge(&frame.plan, edge);
            if strip_plan.buffer.width == 0 || strip_plan.buffer.height == 0 {
                continue; // empty strip: no surface at all
            }
            let strip_placement = placement(strip_plan.buffer, frame.screen, zones[index]);
            if let Err(reason) =
                frame.open_strip(index, strip_placement, shm, qh, layer_shell)
            {
                eprintln!("oh-shell desktop: {edge:?} strip stays unmapped: {reason}");
            }
        }
        frame
    }

    /// Creates one strip's surface, pool and input region, applies its
    /// placement, then commits bufferless to request the first configure.
    /// Fail-closed: a missing pool or input region leaves the edge
    /// unmapped (the OSD's rule — never a surface that swallows clicks).
    fn open_strip<D>(
        &mut self,
        index: usize,
        placement: Placement,
        shm: &Shm,
        qh: &QueueHandle<D>,
        layer_shell: &LayerShell,
    ) -> Result<(), String>
    where
        D: Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        let edge = EDGES[index];
        // The one rule: a placement with a zero dimension and a missing
        // matching anchor is never committed (it would kill the client).
        if layer_request(placement.anchor, placement.size).is_none() {
            return Err(format!(
                "refusing a {}-wide {}-high placement without matching anchors",
                placement.size.0, placement.size.1
            ));
        }
        let device_rect = scale_rect(plan_edge(&self.plan, edge).buffer, self.scale);
        let pool = SlotPool::new(strip_pool_bytes(device_rect), shm)
            .map_err(|err| format!("cannot create the pool ({err})"))?;
        let region =
            build_region(&self.compositor, plan_edge(&self.plan, edge))
                .ok_or_else(|| "cannot build the input region".to_string())?;
        let surface = self.compositor.create_surface(qh);
        let layer = layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Top,
            Some(NAMESPACE),
            self.output.as_ref(),
        );
        apply_placement(&layer, &placement);
        // Initial commit without a buffer; the compositor answers with a
        // configure (the bar's first-commit convention). The placement is
        // already validated above; the funnel is the commit gate.
        commit_checked(&layer, placement.anchor, placement.size);
        self.lifecycle[index].on_request();
        self.strips[index] =
            Some(Strip { edge, layer, pool, region: Some(region), placement, canvas: None, canvas_size: (0, 0) });
        Ok(())
    }

    /// Whether this frame owns `layer` (configure/closed routing).
    pub fn owns(&self, layer: &LayerSurface) -> bool {
        self.strips
            .iter()
            .flatten()
            .any(|strip| strip.layer == *layer)
    }

    /// The edge of the strip behind `surface` — the routing unit routes
    /// the rail (left) strip's items and, since T6, the top strip's
    /// dashboard page (the other paper strips carry no items).
    pub fn surface_edge(&self, surface: &wl_surface::WlSurface) -> Option<Edge> {
        self.strips.iter().flatten().find_map(|strip| {
            (strip.layer.wl_surface() == surface).then_some(strip.edge)
        })
    }

    /// F18 T2 (S4): one strip's layer-surface keyboard interactivity —
    /// `Exclusive` while the Wi-Fi password entry owns the keyboard
    /// (the launcher's own grab rule), `None` on entry end so the
    /// compositor hands focus back. Takes effect on the strip's next
    /// commit (the keystroke's repaint commits it).
    pub fn set_strip_keyboard_interactivity(
        &self,
        edge: Edge,
        mode: KeyboardInteractivity,
    ) -> bool {
        self.strips
            .iter()
            .flatten()
            .find(|strip| strip.edge == edge)
            .map(|strip| {
                strip.layer.set_keyboard_interactivity(mode);
                true
            })
            .unwrap_or(false)
    }

    /// Whether one of this frame's LIVE strip surfaces is `surface` — the
    /// routing unit's identity check, made fresh per event: frames are
    /// removed (closed, output death) and re-created between events, so
    /// a retired surface can never match and route a stale click.
    pub fn owns_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        self.strips
            .iter()
            .flatten()
            .any(|strip| strip.layer.wl_surface().id() == surface.id())
    }

    /// The output proxy this frame rides (menu/banner targeting).
    pub fn output(&self) -> Option<&wl_output::WlOutput> {
        self.output.as_ref()
    }

    /// Whether this frame belongs to `output` (hotplug teardown).
    pub fn output_matches(&self, output: &wl_output::WlOutput) -> bool {
        self.output.as_ref() == Some(output)
    }

    /// The output's config name (`None` = compositor-chosen).
    pub fn output_name(&self) -> Option<&str> {
        self.output_name.as_deref()
    }

    /// The logical screen size this frame is currently planned for.
    pub fn screen(&self) -> (u32, u32) {
        self.screen
    }

    /// The rail's hit-test layout of the last drawn frame (rail-local
    /// logical px, the surface origin being the screen's top-left) — the
    /// routing unit hit-tests [`RailLayout::hit_at`] against it.
    /// F18 T3 (S5): the frame's currently open popout, if any (the
    /// scan's open-panel gate reads it).
    pub fn current_popout(&self) -> Option<&crate::desktop::popout::Popout> {
        self.drawers.popout().current()
    }

    /// F18 T3 (S5): whether the popout box is visibly shown right now.
    pub fn popout_showing(&self) -> bool {
        self.drawers.popout().showing()
    }

    pub fn rail_layout(&self) -> Option<&RailLayout> {
        self.rail_layout.as_ref()
    }

    /// This output's drawer state: queries (progress, `is_modal`,
    /// `next_wakeup`, `any_active`) for the shell's animation scheduling.
    pub fn drawers(&self) -> &DrawerState {
        &self.drawers
    }

    /// Drives this output's drawer state — edge/hover/IPC events and
    /// [`DrawerState::tick`] — then follow with
    /// [`DesktopFrame::apply_drawers`] to re-plan the strips.
    pub fn drawers_mut(&mut self) -> &mut DrawerState {
        &mut self.drawers
    }

    /// The drawer's chosen tab (per output — the reference's drawer
    /// component keeps its page alive across open/close).
    pub fn dash_tab(&self) -> DashTab {
        self.dash_tab
    }

    /// Switches the drawer's chosen tab: marks the frame dirty (one
    /// redraw; the page paints only in the top strip). Returns whether
    /// the tab changed — a same-tab press repaints nothing.
    pub fn set_dash_tab(&mut self, tab: DashTab) -> bool {
        if tab == self.dash_tab {
            return false;
        }
        self.dash_tab = tab;
        self.mark_dirty();
        true
    }

    /// The dashboard slot a pointer press on this frame's strips
    /// resolves to: a hit target off the PUBLISHED page layout, the
    /// seek slider with its press fraction, or `None`
    /// (a rail pixel, a strip before its first page draw, or page
    /// pixels outside every routable region). Fail-closed like the
    /// rail: only a committed top draw routes. The top strip's surface
    /// origin is the screen's top row and its buffer's left edge, so a
    /// surface-local position IS a layout coordinate (logical px).
    pub fn dashboard_slot_at(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
    ) -> Option<DashSlot> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        if strip.edge != Edge::Top {
            return None;
        }
        let (x, y) = (x as f32, y as f32);
        let layout = self.dash_layout.as_ref()?;
        if let Some(item) = layout.hit_at(x, y) {
            return Some(DashSlot::Target(item.target.clone()));
        }
        // The seek slider's drag band: the 4px groove plus a margin, so
        // the thin track is grabbable.
        let slider = layout.slider.as_ref()?;
        let (gx, gy, gw, gh) = slider.groove;
        let band = crate::render::dashboard::SLIDER_GRAB;
        if x >= gx - band && x <= gx + gw + band && y >= gy - band && y <= gy + gh + band {
            return Some(DashSlot::Slider {
                value: ((x - gx) / gw.max(1.0)).clamp(0.0, 1.0),
                identity: slider.identity.clone(),
                owner: slider.owner.clone(),
            });
        }
        None
    }

    /// F16 S15: the clamped seek fraction for an in-flight dashboard drag
    /// at a surface point. Steering reads THIS, never the contained slot:
    /// a drag that strays off the slider still lands on its clamped ends
    /// (the implicit pointer grab keeps the motion arriving on the
    /// pressed surface). `None` off the top strip or without a committed
    /// page draw.
    pub fn dash_steering_fraction(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
    ) -> Option<f32> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        if strip.edge != Edge::Top {
            return None;
        }
        let slider = self.dash_layout.as_ref()?.slider.as_ref()?;
        let (gx, gw) = (slider.groove.0, slider.groove.2);
        Some(((x as f32 - gx) / gw.max(1.0)).clamp(0.0, 1.0))
    }

    /// F15 T7: the panel slot a pointer press on this frame's strips
    /// resolves to: a routable item or a level slider off the PUBLISHED
    /// page layout, fail-closed like the dashboard — only a committed
    /// page draw routes, and a strip whose page never paints (a closed
    /// drawer) has no published layout to hit. The left strip answers
    /// the controls page, the right the session page, the top the
    /// notification corner (the dashboard's own route stays separate);
    /// the bottom strip's launcher page routes separately since T8
    /// ([`Self::launcher_slot_at`]). The published layouts are
    /// strip-local logical px, the surface-local pointer position's own
    /// space.
    pub fn panel_slot_at(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
    ) -> Option<PanelSlot> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        let layout = match strip.edge {
            Edge::Left => self.controls_layout.as_ref()?,
            Edge::Right => self.session_layout.as_ref()?,
            Edge::Top => self.notes_layout.as_ref()?,
            Edge::Bottom => return None,
        };
        panel_slot_in(layout, x as f32, y as f32)
    }

    /// F17 T14: the toast card under a pointer press on this frame's top
    /// strip — its notification id, off the PUBLISHED press layout,
    /// fail-closed like every page: only a committed toast draw routes
    /// (the corner painting the center page publishes no toasts).
    pub fn toast_at(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
    ) -> Option<u32> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        if strip.edge != Edge::Top {
            return None;
        }
        toast_hit_at(self.toast_hits.as_ref()?, x as f32, y as f32)
    }

    /// F16 S7: the OSD panel's slider under a pointer press on this
    /// frame's right strip — fail-closed like every page: only a
    /// committed OSD draw routes (a closed panel, a session showing in
    /// its place, has no published layout to hit).
    pub fn osd_slot_at(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
    ) -> Option<(SliderKind, f64)> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        if strip.edge != Edge::Right {
            return None;
        }
        osd_slot_in(self.osd_layout.as_ref()?, x as f32, y as f32)
    }

    /// F16 S7: the clamped drag fraction for an in-flight OSD drag's
    /// own slider at a surface point. Steering reads THIS, never the
    /// contained slot: a drag that strays outside the panel still lands
    /// on the column's clamped ends (the implicit pointer grab keeps
    /// the motion arriving on the pressed surface). `None` off the
    /// right strip or without a committed OSD draw.
    pub fn osd_steering_fraction(
        &self,
        surface: &wl_surface::WlSurface,
        kind: SliderKind,
        x: f64,
        y: f64,
    ) -> Option<f64> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        if strip.edge != Edge::Right {
            return None;
        }
        osd_drag_fraction(self.osd_layout.as_ref()?, kind, x as f32, y as f32)
    }

    /// F16 T4: the launcher slot a pointer press on this frame's strips
    /// resolves to: an entry row off the PUBLISHED page layout,
    /// fail-closed like every page — only a committed bottom draw routes,
    /// and a closed launcher has no published layout to hit. The bottom
    /// strip's surface-local position IS the published layout's
    /// coordinate space (strip-local logical px). The field routes
    /// nothing since T4 (the keyboard already sits on the strip).
    pub fn launcher_slot_at(&self, x: f64, y: f64) -> Option<LauncherSlot> {
        // Only an OPEN launcher routes: a closing drawer still shows its
        // last published page, but a press on a row must not relaunch or
        // reopen it (defect 8 of the L8 review).
        launcher_press_slot(
            self.drawers.is_open(drawer::Drawer::Launcher),
            self.launcher_layout.as_ref(),
            x as f32,
            y as f32,
        )
    }

    /// T10: whether the published carousel's field clear button sits under
    /// the point. The same OPEN gate as [`Self::launcher_slot_at`]: a
    /// closing drawer's stale page routes nothing.
    pub fn launcher_clear_at(&self, x: f64, y: f64) -> bool {
        self.drawers.is_open(drawer::Drawer::Launcher)
            && self
                .launcher_layout
                .as_ref()
                .is_some_and(|published| published.clear_at(x as f32, y as f32))
    }

    /// T10: the clear button's semantics (the reference `SearchBar`'s
    /// `onClicked: root.clear()`): the whole query goes, the page falls
    /// back to the ranked app list, the drawer re-measures (the carousel's
    /// band is wider than the app page) and repaints. `false` when the
    /// launcher is closed or the query is already empty (nothing to do).
    pub fn launcher_clear_query(&mut self) -> bool {
        if !self.drawers.is_open(drawer::Drawer::Launcher) || self.launcher_input.query().is_empty()
        {
            return false;
        }
        self.launcher_input.clear_query(&self.launcher_catalog);
        self.launcher_rows_rebuild();
        self.refresh_launcher_size();
        self.launcher_dirty = true;
        true
    }

    /// F16 T3: the rail popout's hit layout, or `None` when no popout
    /// shows or no content can render (a tray menu before its tree
    /// arrives, an active window behind a "Desktop" rail) — the caller
    /// keeps the previous measured box in that case, exactly the
    /// launcher's keep-last rule.
    fn popout_content(&self, model: &BarModel) -> Option<render_popout::Content> {
        match self.drawers.popout().current()? {
            crate::desktop::popout::Popout::Audio { .. } => {
                Some(render_popout::Content::Audio {
                    sinks: model.audio.sinks.clone(),
                    sources: model.audio.sources.clone(),
                    default_sink: model.audio.output.name.clone(),
                    default_source: model.audio.mic.name.clone(),
                    volume: model.audio.output.volume,
                    muted: model.audio.output.muted,
                    available: model.audio.output.available,
                })
            }
            crate::desktop::popout::Popout::ActiveWindow => {
                // "Desktop" shows no popout (the reference's rule): a
                // focused window carries the full title over its app id.
                (!model.focused_app.is_empty()).then(|| render_popout::Content::ActiveWindow {
                    icon: model.focused_app_icon.clone(),
                    title: if model.focused_app_title.is_empty() {
                        model.focused_app.clone()
                    } else {
                        model.focused_app_title.clone()
                    },
                    app_id: model.focused_app.clone(),
                })
            }
            crate::desktop::popout::Popout::TrayMenu { key } => {
                self.tray_menu.page(key)
            }
            crate::desktop::popout::Popout::TrayTip { key } => {
                // F17 T6 S6: the tip's title the wiring stored at focus
                // time (the item's SNI Title); without it the box stays
                // suppressed — never an empty rectangle.
                (self.tray_tip_key.as_deref() == Some(key.as_str()))
                    .then(|| render_popout::Content::TrayTip {
                        title: self.tray_tip_title.clone(),
                    })
            }
            crate::desktop::popout::Popout::Wifi => {
                // F18 T2 (S4): the panel draws whatever Wi-Fi state
                // exists (the slot only exists while it does, so the
                // gate mirrors the Power arm). The password entry view
                // replaces the list while it is open; its mask is
                // dots-only by construction.
                model.wifi.is_some().then(|| render_popout::Content::Wifi {
                    enabled: model.wifi.as_ref().is_some_and(|wifi| wifi.enabled),
                    networks: model
                        .wifi
                        .as_ref()
                        .map(|wifi| wifi.networks.clone())
                        .unwrap_or_default(),
                    attempt: model.wifi_attempt.clone(),
                    entry: model.wifi_entry.clone(),
                })
            }
            crate::desktop::popout::Popout::Bluetooth => {
                // F18 T3 (S5): the panel draws whatever Bluetooth state
                // exists (the slot only exists while it does, so the
                // gate mirrors the Wi-Fi arm).
                model.bluetooth.as_ref().map(|state| render_popout::Content::Bluetooth {
                    state: state.clone(),
                    attempt: model.bluetooth_attempt.clone(),
                })
            }
            crate::desktop::popout::Popout::Power => {
                // F18 T1 (S2/S3): the panel draws whatever power state
                // exists - the battery line when a battery is present,
                // the profile rows when the daemon answers. If both
                // vanished while the box was open (a daemon died), the
                // box is suppressed, never an empty rectangle (the
                // tray-tip's rule).
                (model.battery.is_some() || model.power_profiles.is_some()).then(
                    || render_popout::Content::Power {
                        battery: model.battery,
                        profiles: model
                            .power_profiles
                            .as_ref()
                            .map(|profiles| profiles.available.clone())
                            .unwrap_or_default(),
                        active: model
                            .power_profiles
                            .as_ref()
                            .map(|profiles| profiles.active.clone()),
                    },
                )
            }
        }
    }

    /// F17 T6 S6: stores the hover tip's title for `key` (a menu-less
    /// tray item's SNI Title, resolved by the wiring at focus time).
    /// The page renders from this on the next draw.
    pub fn set_tray_tip(&mut self, key: &str, title: &str) {
        self.tray_tip_key = Some(key.to_string());
        self.tray_tip_title = title.to_string();
    }

    /// F16 T3/S10: whether the stored tray menu belongs to `key`'s
    /// current menu identity (the wiring checks before re-requesting a
    /// fetch; a re-registered item under the same key refetches).
    pub fn has_tray_menu(&self, key: &str, service: &str, path: &str) -> bool {
        self.tray_menu.is_stored(key, service, path)
    }

    /// F16 T3: the stored tray menu tree, cloned for the press decision
    /// (a submenu row's expansion resolves against the drawn tree).
    pub fn tray_menu_tree(&self) -> Option<crate::menu::MenuTree> {
        self.tray_menu.tree()
    }

    /// F16 T3/S10: stores the fetched menu tree for `key`'s
    /// `(service, path)` menu (the wiring calls this when the worker's
    /// layout event lands for an open tray-menu popout) and marks the
    /// frame dirty. Empty layouts are refused (never an empty box) and a
    /// late answer from another menu identity is stale.
    pub fn set_tray_menu(
        &mut self,
        key: &str,
        source: (&str, &str),
        tree: crate::menu::MenuTree,
    ) -> TrayMenuAdoption {
        let matches_current =
            matches!(&self.drawers.popout().current(), Some(crate::desktop::popout::Popout::TrayMenu { key: current }) if current == key);
        let outcome = self.tray_menu.adopt(matches_current, key, source, tree);
        if outcome == TrayMenuAdoption::Adopted {
            self.mark_dirty();
        }
        outcome
    }

    /// F16 T3: pushes a submenu level (a parent row's press) and marks
    /// the frame dirty. Returns whether the row actually opens a submenu
    /// in the stored tree (fail-closed: an unknown id decides nothing).
    pub fn push_tray_menu_path(&mut self, id: u32) -> bool {
        if self.tray_menu.open_level(id) {
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    /// F16 T3: pops one submenu level (the Back row's press); a root
    /// view has nothing to pop. Marks the frame dirty when it popped.
    pub fn pop_tray_menu_path(&mut self) -> bool {
        if self.tray_menu.close_level() {
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    /// F17 T11 S14: converts the open tray-menu popout into the item's
    /// title tip (a fetch that answered EMPTY for the current popout — the
    /// live Cachy-Update applet's permanently empty menu). The stored menu
    /// state clears (the wiring's sync then stops the worker watch), the
    /// tip content lands before the next draw, and the box re-foczes on the
    /// TrayTip identity ready to paint. Refused under a modal drawer (the
    /// caller's routing reset makes the next motion re-decide). Returns
    /// whether the conversion happened.
    pub fn fallback_tray_menu_to_tip(&mut self, key: &str, title: &str, now: Duration) -> bool {
        self.tray_menu.clear();
        self.set_tray_tip(key, title);
        let center = self.drawers.popout().center();
        let converted = self.drawers.focus_popout(
            crate::desktop::popout::Popout::TrayTip { key: key.to_string() },
            center,
            now,
        );
        if converted {
            self.drawers.set_popout_ready(true, now);
        }
        self.mark_dirty();
        converted
    }

    /// F16 T3: clears the stored tray menu (the popout closed or
    /// switched away). Marks the frame dirty when a menu was stored.
    pub fn clear_tray_menu(&mut self) {
        if self.tray_menu.clear() {
            self.mark_dirty();
        }
    }

    /// F16 T3: whether the popout's shown box contains an output-space
    /// `point` (logical px) — the popout hover's containment half, the
    /// [`drawer_at`](crate::desktop::drawer::drawer_at) rule for the
    /// popout's own span. `false` with an off desktop.
    pub fn popout_contains(&self, desktop: &DesktopConfig, point: (f32, f32)) -> bool {
        let Some(spans) = drawer::frame_spans(desktop, self.screen, &self.drawer_sizes, &self.drawers)
        else {
            return false;
        };
        let span = spans.popout;
        popout_box_contains(span, desktop.rail.width as f32, point)
    }

    /// F16 T3: forgets the popout's routing memory (a modal drawer's
    /// open/close or an announcement invalidates it, so the next motion
    /// re-decides instead of trusting a hit the state refused).
    pub fn reset_popout_routing(&mut self) {
        self.popout_hit = None;
    }

    /// F16 T3: routes one pointer position through the popout router —
    /// the frame's routed memory decides the transitions (an identical
    /// re-hit decides nothing) and returns them for the caller to apply
    /// at its own instant.
    pub fn route_popout_hit(
        &mut self,
        hit: Option<PopoutPointerHit>,
    ) -> Vec<crate::desktop::popout::PopoutPointerEvent> {
        let events = crate::desktop::popout::popout_pointer_events(self.drawers.popout(), self.popout_hit.take(), hit.clone());
        self.popout_hit = hit;
        events
    }

    /// F16 T3: the pointer left this frame's left strip — off both rail
    /// and box (the box lives on the strip): the routed memory alone
    /// decides, and the hit is forgotten.
    pub fn route_popout_leave(&mut self) -> Vec<crate::desktop::popout::PopoutPointerEvent> {
        let events = crate::desktop::popout::popout_pointer_events(self.drawers.popout(), self.popout_hit.take(), None);
        self.popout_hit = None;
        events
    }

    /// F16 T3: the popout slot a pointer press on this frame's left
    /// strip resolves to: a row or the volume slider off the PUBLISHED
    /// page layout, fail-closed like every page — only a committed popout
    /// draw routes, and a closed popout has no published layout to hit.
    pub fn popout_slot_at(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
    ) -> Option<PopoutSlot> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        if strip.edge != Edge::Left {
            return None;
        }
        popout_slot_in(self.popout_layout.as_ref()?, x as f32, y as f32)
    }

    /// F16 T3: the clamped drag fraction for the popout's volume slider
    /// at a surface point. Steering rides THIS (a drag that strays
    /// outside the box still lands on the groove's clamped ends), while
    /// presses ride [`Self::popout_slot_at`]. `None` off the left strip
    /// or without a committed popout draw.
    pub fn popout_steering_fraction(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        _y: f64,
    ) -> Option<f64> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        if strip.edge != Edge::Left {
            return None;
        }
        let (groove, _) = self.popout_layout.as_ref()?.slider?;
        let (gx, _, gw, _) = groove;
        Some(((x as f32 - gx) / gw.max(1.0)).clamp(0.0, 1.0) as f64)
    }

    /// F16 T4: replaces the launcher's catalog (the wiring feeds the F12
    /// discovery once per process) and re-ranks from the fresh list.
    /// Marks the frame dirty: the next draw re-measures the launcher's
    /// depth from the fresh rows (the T7 re-measure contract — the
    /// drawer resizes at its next driven instant).
    pub fn set_launcher_catalog(&mut self, catalog: Catalog) {
        self.launcher_catalog = catalog;
        self.launcher_reset();
        self.launcher_dirty = true;
        self.mark_dirty();
    }

    /// F16 T4: clears the typed state and re-ranks the fresh page — the
    /// close rule ("text clears on close") and the catalog-reload path's
    /// one reset. F16 T5: the carousel's caches go with it — the scanned
    /// listing, the in-flight decode marks and every decoded thumbnail
    /// (the idle-memory rule: what the drawer held, the drawer returns).
    pub fn launcher_reset(&mut self) {
        self.launcher_input.reset();
        self.launcher_input.rank_over(&self.launcher_catalog);
        self.launcher_rows_rebuild();
        self.wallpaper_cache.clear();
        self.wallpaper_wheel = WheelSteps::default();
        self.wallpaper_scan_requested = None;
        self.wallpaper_scan_have = None;
        self.launcher_dirty = false;
    }

    /// F16 T5: which list the query drives (the frame's paint/measure
    /// dispatch reads it).
    pub fn launcher_mode(&self) -> LauncherMode {
        self.launcher_input.mode()
    }

    /// F16 T5: one wheel step over the open launcher. The carousel walks
    /// its path (up = previous) and the app list walks rows; the scroll
    /// window follows the selection. Returns whether the selection moved
    /// (the wiring then repaints and feeds the carousel's decode window).
    pub fn launcher_wheel(&mut self, up: bool, border: u32) -> bool {
        if !self.launcher_input.is_active() {
            return false;
        }
        let viewport = self.launcher_viewport(border);
        let delta = if up { -1 } else { 1 };
        if !self.launcher_input.move_selection(delta, viewport) {
            return false;
        }
        // A wheel step is a real interaction: it engages like a key.
        self.drawers.set_engaged(true);
        self.launcher_rows_rebuild();
        self.refresh_launcher_size();
        self.launcher_dirty = true;
        true
    }

    /// F17 T11 S15b: one axis event against the carousel wheel's step
    /// accumulator — a wheel notch (`value120` ±120) steps once; a
    /// touchpad's pixel deltas accumulate into the same budget, so a
    /// glide steps at the notch's pace, never per event. Inert while the
    /// launcher is closed (the carry resets with the drawer's caches).
    pub fn launcher_axis(&mut self, value120: i32, absolute: f64, border: u32) -> bool {
        let Some(up) = self.wallpaper_wheel.step(value120, absolute) else {
            return false;
        };
        self.launcher_wheel(up, border)
    }

    /// F16 T5: whether this frame's open carousel still needs the scan
    /// of `dir` — wallpaper mode live, this dir neither requested nor
    /// fulfilled (a config change mid-session re-requests naturally).
    pub fn launcher_wants_scan(&self, dir: &Path) -> bool {
        self.launcher_mode() == LauncherMode::Wallpaper
            && self.wallpaper_scan_have.as_deref() != Some(dir)
            && self.wallpaper_scan_requested.as_deref() != Some(dir)
    }

    /// F16 T5: marks `dir` requested (the wiring's dedupe mark).
    pub fn launcher_scan_requested(&mut self, dir: &Path) {
        self.wallpaper_scan_requested = Some(dir.to_path_buf());
    }

    /// F16 T5: the scan landed for `dir` on a frame that asked for it:
    /// feeds the model (re-ranks the live query against it), remembers
    /// the fulfilled dir. Returns whether this frame consumed it.
    pub fn launcher_take_scan(&mut self, dir: &Path, paths: &[PathBuf]) -> bool {
        if self.launcher_mode() != LauncherMode::Wallpaper
            || self.wallpaper_scan_requested.as_deref() != Some(dir)
        {
            return false;
        }
        self.wallpaper_scan_requested = None;
        self.wallpaper_scan_have = Some(dir.to_path_buf());
        self.launcher_input.set_wallpapers(paths.to_vec());
        self.launcher_rows_rebuild();
        self.drawers.set_engaged(true);
        self.refresh_launcher_size();
        // The page changed: mark the launcher surface so the handler's
        // draw is not a no-op.
        self.launcher_dirty = true;
        true
    }

    /// F16 T5: the decoded thumbnails the carousel still needs — the
    /// bounded window around the selection, minus what is cached, failed
    /// or already in flight (the cache's own rule, see [`ThumbCache`]).
    /// Returns the paths to request.
    pub fn launcher_missing_thumbs(&mut self) -> Vec<PathBuf> {
        self.wallpaper_cache.missing(&self.launcher_input)
    }

    /// F16 T5: one thumbnail landed. Only a live carousel accepts (a
    /// closed drawer's cache is empty by contract). A success evicts only
    /// entries outside the wanted window, so it can never be re-requested
    /// in a decode loop.
    pub fn launcher_accept_thumb(
        &mut self,
        path: PathBuf,
        thumb: Option<Arc<tiny_skia::Pixmap>>,
    ) -> bool {
        let accepted = self
            .wallpaper_cache
            .accept(&self.launcher_input, path, thumb);
        if accepted {
            // A landed thumbnail changes pixels: mark the page's surface.
            self.launcher_dirty = true;
        }
        accepted
    }

    /// Forgets in-flight thumbnail marks without dropping cached thumbs
    /// (an output removal shifts the worker's per-frame origins).
    pub fn launcher_forget_preview_requests(&mut self) {
        self.wallpaper_cache.forget_requests();
    }

    /// F16 T4: whether the typed state still holds anything (the
    /// wiring's close-sync probe — a closed drawer must not keep a
    /// query, a selection or the engagement bit).
    pub fn launcher_is_active(&self) -> bool {
        self.launcher_input.is_active()
    }

    /// F16 T4: maps the ranked results into the painter's rows — one
    /// rebuild per keystroke, never per frame.
    fn launcher_rows_rebuild(&mut self) {
        self.launcher_rows = match self.launcher_input.mode() {
            LauncherMode::Apps => self
                .launcher_input
                .results_iter()
                .filter_map(|index| self.launcher_catalog.entries.get(index))
                .map(launcher_row_of)
                .collect(),
            // The `>` action rows paint through the same app page: their
            // name over their description, the theme icon leading.
            LauncherMode::Actions => self
                .launcher_input
                .results_iter()
                .filter_map(|index| ACTIONS.get(index))
                .map(|action| LauncherEntry {
                    key: action.id.to_string(),
                    kind: crate::render::launcher::LauncherRowKind::Action,
                    name: action.name.to_string(),
                    detail: Some(action.desc.to_string()),
                    icon: action.icon.to_string(),
                })
                .collect(),
            // The carousel paints its own page; no rows.
            LauncherMode::Wallpaper => Vec::new(),
        };
    }

    /// F16 T5: runs one action row's command (a press on the `>` list).
    /// Returns whether the page changed (the wiring then repaints and
    /// feeds the carousel's scan).
    pub fn launcher_activate_action(&mut self, id: &str) -> bool {
        if !self.launcher_input.activate_action(id) {
            return false;
        }
        self.launcher_rows_rebuild();
        self.drawers.set_engaged(true);
        self.refresh_launcher_size();
        self.launcher_dirty = true;
        true
    }

    /// F16 T4: rows the launcher viewport shows on THIS output — the
    /// reference's maxShown, clamped to what the screen's depth fits
    /// (the drawer's own envelope: screen height less the frame band).
    pub fn launcher_viewport(&self, border: u32) -> usize {
        launcher::viewport_rows_for_depth(self.screen.1.max(1) as f32 - border as f32)
    }

    /// F16 T4: the page snapshot the painter and the hit tests render —
    /// the ranked rows under the typed state's scroll window and
    /// selection.
    pub fn launcher_page(&self, border: u32) -> LauncherPage<'_> {
        LauncherPage {
            rows: &self.launcher_rows,
            query: self.launcher_input.query(),
            selected: (self.launcher_input.selected() < self.launcher_rows.len())
                .then_some(self.launcher_input.selected()),
            first_row: self.launcher_input.scroll(),
            viewport: self.launcher_viewport(border),
        }
    }

    /// F16 T4: the same page, owned — the strip draw loop borrows the
    /// frame mutably (its pools), so the page cannot ride a borrow
    /// through it. One small clone per draw (≤ [`launcher::MAX_SHOWN`]
    /// rows).
    /// F16 T4: the page snapshot the painter and the hit tests render —
    /// the ranked rows under the typed state's scroll window and
    /// selection; since T5 (S6) the carousel snapshot when the query is
    /// in the wallpaper mode (entries carrying their cached thumbnails).
    fn launcher_snapshot(&self, border: u32) -> LauncherSnapshot {
        if self.launcher_mode() == LauncherMode::Wallpaper {
            let dir = self
                .wallpaper_scan_have
                .clone()
                .or(self.wallpaper_scan_requested.clone())
                .map(|path| shorten_home(&path))
                .unwrap_or_default();
            return LauncherSnapshot::Wallpaper {
                entries: self.wallpaper_entries(),
                query: self.launcher_input.query().to_string(),
                selected: self.launcher_input.selected(),
                width: self.launcher_wallpaper_width(),
                dir,
            };
        }
        let page = self.launcher_page(border);
        LauncherSnapshot::Apps {
            rows: page.rows.to_vec(),
            query: page.query.to_string(),
            selected: page.selected,
            first_row: page.first_row,
            viewport: page.viewport,
        }
    }

    /// Re-measures the launcher's drawer box from its live page (the
    /// reference's depth-at-rows rule) so the very drive that changed the
    /// page also re-plans its span. `draw` re-measures again from the full
    /// model; this is the launcher-only half.
    fn refresh_launcher_size(&mut self) {
        let border = self.logical.border.max(0.0) as u32;
        let snapshot = self.launcher_snapshot(border);
        let (width, height) = snapshot.measured();
        self.drawer_sizes.launcher_width = width;
        self.drawer_sizes.launcher_height = height;
    }

    /// F16 T5: the carousel's entries — the model's filtered paths
    /// carrying their cached thumbnails (Arc-cloned; undecodable and
    /// in-flight paths paint the placeholder).
    fn wallpaper_entries(&self) -> Vec<WallpaperThumb> {
        (0..self.launcher_input.results_len())
            .filter_map(|row| self.launcher_input.wallpaper_at(row).cloned())
            .map(|path| WallpaperThumb {
                name: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                thumb: self.wallpaper_cache.thumb(&path).cloned(),
                path,
            })
            .collect()
    }

    /// F16 T5: the carousel band's width on THIS output: how many items
    /// fit between the rail band and the frame's far fillets (the same
    /// envelope the drawer span clamps into), the reference's own
    /// numItems rules applied. Pure arithmetic off the geometry.
    fn launcher_wallpaper_width(&self) -> f32 {
        // The screen envelope the bottom span can occupy (the same walls
        // the drawer span clamps into), less the page's own padding.
        let envelope = (self.logical.width
            - self.logical.rail
            - self.logical.border
            - 2.0 * drawer::LAUNCHER_RADIUS)
            .max(launcher::WALL_BOX_W);
        launcher::carousel_drawer_width(envelope, self.launcher_input.results_len())
    }

    /// F16 T4: one key press against the launcher's typed state, while
    /// the drawer is open (fail-closed otherwise — keys only arrive when
    /// the strip holds the keyboard, and the strip only holds it while
    /// the drawer is open). A mutation mirrors the engagement bit into
    /// the drawer state (the close rules read it there) and rebuilds the
    /// ranked rows; the caller repaints.
    pub fn launcher_key(
        &mut self,
        border: u32,
        keysym: smithay_client_toolkit::seat::keyboard::Keysym,
        utf8: Option<&str>,
        mods: LauncherMods,
    ) -> LauncherKeyOutcome {
        if !self.drawers.is_open(drawer::Drawer::Launcher) {
            return LauncherKeyOutcome::Ignored;
        }
        let viewport = self.launcher_viewport(border);
        let outcome =
            self.launcher_input
                .key(&self.launcher_catalog, keysym, utf8, mods, viewport);
        if keystroke_dirties(&outcome) {
            self.drawers.set_engaged(true);
            self.launcher_rows_rebuild();
            // A keystroke changed the painted page (query, caret or
            // selection): the launcher surface owes a redraw even when its
            // geometry does not change, and the drawer span re-measures
            // over the fresh row count in the same drive.
            self.refresh_launcher_size();
            self.launcher_dirty = true;
        }
        outcome
    }

    /// F16 T4: pointer hover over the launcher page — the row under the
    /// PUBLISHED layout at a surface point selects (hover selects, the
    /// reference's StateLayer behavior); a page-less or off-row hover
    /// changes nothing. Returns whether the page changed (the caller
    /// repaints).
    pub fn launcher_hover_row_at(&mut self, x: f64, y: f64, border: u32) -> bool {
        let Some(item) = self.launcher_slot_raw_at(x, y) else {
            return false;
        };
        if !self.drawers.is_open(drawer::Drawer::Launcher) {
            return false;
        }
        let viewport = self.launcher_viewport(border);
        self.launcher_input.hover_row(item.row, viewport)
    }

    /// F16 T4: the raw published-layout hit under a surface point (rows
    /// only — the field routes nothing). The hover route and the
    /// click-outside test share it.
    fn launcher_slot_raw_at(&self, x: f64, y: f64) -> Option<&LauncherItem> {
        self.launcher_layout.as_ref()?.hit_at(x as f32, y as f32)
    }

    /// F16 T4: whether a surface point lands inside the launcher page's
    /// drawn box (the rows area plus the field) — the click-outside
    /// dismissal's "inside" half: a press the page routes nowhere but
    /// inside the drawer must NOT dismiss it.
    pub fn launcher_hole_contains(&self, x: f64, y: f64) -> bool {
        self.launcher_layout
            .as_ref()
            .is_some_and(|layout| layout.hole_contains(x as f32, y as f32))
    }

    /// F16 T4: the one close choke point — retires the typed state (text,
    /// selection, engagement mirror) when the launcher's target is no
    /// longer open. The wiring calls this per frame in every drawer
    /// drive, so EVERY close path (Escape, launch, another drawer, the
    /// leave grace, a reload, the profile hiding) clears the query.
    /// Returns whether anything was cleared (the caller repaints).
    pub fn sync_launcher_closed(&mut self) -> bool {
        if self.drawers.is_open(drawer::Drawer::Launcher) || !self.launcher_is_active() {
            return false;
        }
        self.launcher_reset();
        true
    }

    /// F16 T4 (S5): whether this frame's launcher is engaged (typed into,
    /// or opened by click/logo) — the one fact the launcher surface's input
    /// scope reads.
    pub fn launcher_engaged(&self) -> bool {
        self.drawers.is_open(drawer::Drawer::Launcher) && self.drawers.engaged()
    }

    /// Whether the launcher surface owes a repaint (a key, a hover, a
    /// landed scan or thumbnail, a moved drawer span).
    pub fn launcher_wants_draw(&self) -> bool {
        self.launcher_dirty
    }

    /// Marks the launcher surface dirty (the drawer moved, the page
    /// changed, a preview landed).
    pub fn mark_launcher_dirty(&mut self) {
        self.launcher_dirty = true;
    }

    /// Forgets the published page (the launcher surface is gone): nothing
    /// can route until the next committed draw publishes again.
    pub fn retire_launcher_page(&mut self) {
        self.launcher_layout = None;
        self.launcher_dirty = false;
    }

    /// The page's drawn box in output-local logical px, laid out from the
    /// launcher surface's OWN configured `screen` (never the frame's possibly
    /// stale output size: a configure can arrive before the output update):
    /// the eased bottom span's placement. `None` while the drawer is fully
    /// closed. The input region and the click-outside test share it.
    pub fn launcher_page_box(
        &self,
        desktop: &DesktopConfig,
        screen: (u32, u32),
    ) -> Option<(i32, i32, u32, u32)> {
        let spans = drawer::frame_spans(desktop, screen, &self.drawer_sizes, &self.drawers)?;
        if spans.bottom == frame::Span::CLOSED {
            return None;
        }
        let (origin, shown) =
            launcher_page_placement(spans.bottom, (0, 0), screen.1 as f32, self.scale);
        if shown.0 <= 0.0 || shown.1 <= 0.0 {
            return None;
        }
        let x = origin.0.floor() as i32;
        let y = origin.1.floor() as i32;
        let width = ((origin.0 + shown.0).ceil() as i32 - x).max(0) as u32;
        let height = ((origin.1 + shown.1).ceil() as i32 - y).max(0) as u32;
        (width > 0 && height > 0).then_some((x, y, width, height))
    }

    /// The hot-edge path that peeks the launcher open, in output-local
    /// logical px on the launcher surface's own configured `screen` (the
    /// bottom frame band under the launcher's trigger). `None` when hot
    /// edges are off or the trigger does not exist.
    pub fn launcher_hot_edge_rect(
        &self,
        desktop: &DesktopConfig,
        screen: (u32, u32),
    ) -> Option<(i32, i32, u32, u32)> {
        let trigger = drawer::hot_edge_triggers(desktop, screen, &self.drawer_sizes)
            .into_iter()
            .find(|trigger| trigger.drawer == drawer::Drawer::Launcher)?;
        let border = desktop.frame.border;
        (border > 0 && trigger.extent > 0).then_some((
            trigger.offset as i32,
            screen.1 as i32 - border as i32,
            trigger.extent,
            border,
        ))
    }

    /// Paints the launcher page onto the launcher surface's full-output
    /// canvas at the surface's OWN configured `screen` and publishes exactly
    /// what it painted (the fail-closed page rule). Returns whether a page
    /// was painted; `launcher_layout` is `None` when nothing was, and the
    /// repaint request is only consumed by a painted page (a failed paint
    /// keeps it owed).
    pub fn paint_launcher_surface(
        &mut self,
        pixmap: &mut tiny_skia::Pixmap,
        engine: &mut TextEngine,
        config: &BarConfig,
        scale: u32,
        screen: (u32, u32),
    ) -> bool {
        let snapshot = self.launcher_snapshot(config.document.desktop.frame.border);
        let painted = paint_launcher_page_at(
            pixmap,
            engine,
            config,
            &snapshot,
            screen,
            &self.drawer_sizes,
            &self.drawers,
            scale,
        );
        self.launcher_layout = painted;
        if self.launcher_layout.is_some() {
            self.launcher_dirty = false;
        }
        self.launcher_layout.is_some()
    }

    /// The scan this frame is still waiting for, if its carousel is live
    /// (an output removal hands it to a surviving frame so the queued
    /// result is never lost).
    pub fn launcher_pending_scan(&self) -> Option<PathBuf> {
        (self.launcher_mode() == LauncherMode::Wallpaper)
            .then(|| self.wallpaper_scan_requested.clone())
            .flatten()
    }

    /// Adopts a pending scan from a removed output: request it unless this
    /// frame already has that listing or request.
    pub fn launcher_adopt_pending_scan(&mut self, dir: &Path) {
        if self.launcher_mode() != LauncherMode::Wallpaper {
            return;
        }
        if self.wallpaper_scan_have.as_deref() != Some(dir)
            && self.wallpaper_scan_requested.as_deref() != Some(dir)
        {
            self.wallpaper_scan_requested = Some(dir.to_path_buf());
        }
    }

    /// Replaces the measured drawer boxes (an explicit override seam;
    /// since T7 the draw re-measures the real panels itself, so the
    /// shell never needs this today — T8's launcher may).
    pub fn set_drawer_sizes(&mut self, sizes: DrawerSizes) {
        self.drawer_sizes = sizes;
    }

    /// Bridges the drawers' current depths into the frame (T5): measured
    /// spans become actual geometry — corner included — and the strips
    /// re-plan. An idle state, or a depth change under the whole-pixel
    /// canonicalization, reproduces the exact current plan and touches
    /// nothing: no churn, no redraw, no pool reallocation. Returns
    /// whether the frame re-planned (the caller redraws).
    pub fn apply_drawers<D>(
        &mut self,
        config: &BarConfig,
        layer_shell: Option<&LayerShell>,
        shm: &Shm,
        qh: &QueueHandle<D>,
    ) -> bool
    where
        D: Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        let desktop = &config.document.desktop;
        let Some(spans) =
            drawer::frame_spans(desktop, self.screen, &self.drawer_sizes, &self.drawers)
        else {
            return false; // an off desktop never grows spans
        };
        let scale = self.scale.max(1);
        // S27: the strips' geometry (buffer rects, placement, pool) rides
        // the union of the SHOWN spans and the SETTLED targets while a
        // leg animates: one resize at arm, one at settle, instead of a
        // configure round-trip, a fresh shm pool and a placement
        // re-assert on every animation frame (measured: 1 885 resizes +
        // 2 569 pool swaps in a 14 s hover run). The pages still paint
        // at the shown spans; the hole's cutout leads at the target
        // extents, exactly the settled-open frame's paper.
        let animating = self.drawers.is_animating();
        let geometry_spans = if !animating {
            self.geometry_latch = None;
            spans
        } else {
            self.latched_union(desktop, &spans)
        };
        let mut logical = self.logical.clone();
        let mut device = self.device.clone();
        apply_drawer_spans(&mut logical, &mut device, &geometry_spans, scale);
        // The scrim fades with the SHOWN session depth (the union's
        // fraction would snap to the target at arm — the fade IS the
        // animation).
        let shown_scrim = session_scrim_fraction(&spans.right);
        logical.scrim = shown_scrim;
        device.scrim = shown_scrim;
        // The input regions stay SHOWN: the pointer enters a box only
        // when the box is under it. The plan's buffers cover the union;
        // the shown plan contributes the interactive rects, clipped in.
        let mut shown_logical = logical.clone();
        let mut shown_device = device.clone();
        apply_drawer_spans(&mut shown_logical, &mut shown_device, &spans, scale);
        shown_logical.scrim = shown_scrim;
        shown_device.scrim = shown_scrim;
        let shown_plan = shown_logical.plan();
        let mut plan = logical.plan();
        clip_plan_inputs(&mut plan, &shown_plan);
        // S27 diagnosis (opt-in): name the first field that differs.
        if plan != self.plan {
            let diff = plan_diff(&plan, &self.plan);
            crate::perf::perf_line(|| {
                format!("perf t={} plandiff {diff}", crate::perf::t())
            });
        }
        // S27: a span change on an edge repaints it even when the plan
        // held (a stable union no longer resizes surfaces into dirtying
        // them — the repaint request moves here, per edge).
        let motion_edges = self.spans_motion_edges(&spans);
        if plan == self.plan {
            if motion_edges.is_empty() {
                return false; // idle or sub-pixel: the exact current plan, no churn
            }
            for edge in motion_edges {
                self.mark_edge_motion(edge);
            }
            return false; // pixels owed, no replan
        }
        let zones = exclusive_zones(logical.reservations());
        let device_plan = scale_plan(&plan, scale);
        let left_inputs_before = self.swap_plan(logical, device, plan, device_plan);
        self.sync_strips(zones, &left_inputs_before, layer_shell, shm, qh);
        // S27 diagnosis (opt-in): what still moves the plan.
        let ds = &self.drawers;
        let pop = ds.popout();
        let popout_line = pop
            .current()
            .map(|_| (
                pop.eased(),
                pop.center(),
                pop.height_or(0.0),
                pop.fade(),
                pop.ready(),
            ));
        let toasts = ds.toasts();
        let corner = spans.corner;
        crate::perf::apply_line(
            ds.is_animating(),
            [
                ds.eased_depth(drawer::Drawer::Dashboard),
                ds.eased_depth(drawer::Drawer::Launcher),
                ds.eased_depth(drawer::Drawer::Session),
                ds.eased_depth(drawer::Drawer::Notifications),
                ds.eased_depth(drawer::Drawer::Osd),
            ],
            (self.drawer_sizes.launcher_width, self.drawer_sizes.launcher_height),
            self.drawer_sizes.dashboard,
            self.drawer_sizes.toasts_depth,
            popout_line,
            (toasts.showing(), toasts.eased(), toasts.extent_or(0.0), self.model_toast_rows, corner),
            self.last_draw_now.as_millis() as u64,
            toasts.leg_debug(),
        );
        // A replan that rode a span change still owes those edges their
        // pixels (sync_strips dirties the geometry paths; a same-size
        // union that only moved a cutout would not).
        for edge in motion_edges {
            self.mark_edge_motion(edge);
        }
        true
    }

    /// The geometry spans for the strips' surfaces (S27): the shown
    /// spans, unioned with the settled targets while any leg animates,
    /// LATCHED monotone within one animation episode — a closing leg's
    /// union would otherwise shrink per tick (union(shown, 0) = shown),
    /// and measurement morphs (toast rows expiring) re-target per event,
    /// each shrink costing a resize + pool swap. Idle states ride the
    /// exact shown spans (no union, no churn, latch dropped).
    fn latched_union(
        &mut self,
        desktop: &DesktopConfig,
        shown: &drawer::DrawerSpans,
    ) -> drawer::DrawerSpans {
        let snapped = self.drawers.snapped_to_targets();
        let target = drawer::frame_spans(desktop, self.screen, &self.drawer_sizes, &snapped);
        let (latch, union) =
            Self::latched_union_pure(self.geometry_latch.take(), shown, target.as_ref());
        self.geometry_latch = latch;
        union
    }

    /// The pure half of the latch (unit-tested): one episode's union
    /// never shrinks; the latch drops when the episode settles.
    fn latched_union_pure(
        latch: Option<drawer::DrawerSpans>,
        shown: &drawer::DrawerSpans,
        target: Option<&drawer::DrawerSpans>,
    ) -> (Option<drawer::DrawerSpans>, drawer::DrawerSpans) {
        let mut union = match target {
            Some(target) => shown.union(target),
            None => *shown,
        };
        let latch = match latch {
            Some(latched) => {
                union = union.union(&latched);
                Some(latched.union(&union))
            }
            None => Some(union),
        };
        (latch, union)
    }

    /// The edges whose painted spans moved since the last committed
    /// draw (S27): the per-edge repaint request of an animation tick on
    /// a stable plan.
    fn spans_motion_edges(&self, spans: &drawer::DrawerSpans) -> Vec<Edge> {
        let mut edges = Vec::new();
        let Some(painted) = self.last_swept_spans else {
            return edges; // nothing swept yet: the first draw is owed anyway
        };
        if painted.top != spans.top || painted.corner != spans.corner {
            edges.push(Edge::Top);
        }
        if painted.left != spans.left || painted.popout != spans.popout {
            edges.push(Edge::Left);
        }
        if painted.right != spans.right || painted.osd != spans.osd {
            edges.push(Edge::Right);
        }
        if painted.bottom != spans.bottom
            || (painted.bottom != frame::Span::CLOSED
                && painted.bottom_radius != spans.bottom_radius)
        {
            edges.push(Edge::Bottom);
        }
        edges
    }

    /// A pointer position on one of this frame's live strips, mapped
    /// from surface-local logical px to the edge it rode in on and the
    /// output's logical coordinates — the local-to-output half of the
    /// drawer routing API. Hit-test the returned point against
    /// [`drawer::edge_drawer_at`] (hot edges) and [`drawer::drawer_at`]
    /// (containment). `None` when the surface is not ours.
    pub fn surface_point(
        &self,
        surface: &wl_surface::WlSurface,
        x: f64,
        y: f64,
    ) -> Option<(Edge, (f32, f32))> {
        let strip = self
            .strips
            .iter()
            .flatten()
            .find(|strip| strip.layer.wl_surface().id() == surface.id())?;
        let buffer = plan_edge(&self.plan, strip.edge).buffer;
        Some((strip.edge, (buffer.x as f32 + x as f32, buffer.y as f32 + y as f32)))
    }

    /// The drawer the pointer is over at this frame's output-space
    /// `point` (logical px): shown contents first, then the hot-edge
    /// band — [`drawer::drawer_at`] and [`drawer::edge_drawer_at`] over
    /// this output's live spans. `None` is plain frame or wallpaper.
    pub fn drawer_hit_at(&self, desktop: &DesktopConfig, point: (f32, f32)) -> Option<DrawerHit> {
        drawer_hit_at(desktop, self.screen, &self.drawer_sizes, &self.drawers, point)
    }

    /// Routes one pointer position: the frame's routed memory decides
    /// the transitions against `hit` — an identical re-hit decides
    /// nothing — and returns them for the caller to apply at its own
    /// instant.
    pub fn route_drawer_hit(&mut self, hit: Option<DrawerHit>) -> Vec<DrawerPointerEvent> {
        let events = drawer_pointer_events(&self.drawers, self.pointer_hit, hit);
        self.pointer_hit = hit;
        events
    }

    /// The pointer left this frame's surfaces: the routed memory alone
    /// decides the leave transitions (the leave coordinates nothing) and
    /// the hit is forgotten.
    pub fn route_drawer_leave(&mut self) -> Vec<DrawerPointerEvent> {
        let events = drawer_pointer_events(&self.drawers, self.pointer_hit, None);
        self.pointer_hit = None;
        events
    }

    /// Whether any strip owes a redraw.
    pub fn any_dirty(&self) -> bool {
        self.lifecycle.iter().any(|life| life.dirty)
    }

    /// Marks every strip dirty (a global data change: workspaces, tray
    /// — the clock rides the narrower [`Self::mark_clock_strip_dirty`]).
    /// S27: a data change may alter any static band pixel, so the next
    /// draw damages the full strips (the animation band cannot know
    /// which band pixel moved).
    pub fn mark_dirty(&mut self) {
        self.pending_full_damage = true;
        for life in &mut self.lifecycle {
            life.mark_dirty();
        }
    }

    /// F16 T4: marks ONE strip dirty — the launcher page's keystrokes
    /// and hover-selects repaint only the bottom strip (the T10
    /// narrow-mark convention). S27: data changes owe full damage, as
    /// in [`Self::mark_dirty`].
    pub fn mark_edge_dirty(&mut self, edge: Edge) {
        if let Some(index) = EDGES.iter().position(|candidate| *candidate == edge) {
            self.pending_full_damage = true;
            self.lifecycle[index].mark_dirty();
        }
    }

    /// Marks ONE strip for repaint WITHOUT full-strip damage (S27): the
    /// per-tick span motion of an animation — the damage band plan
    /// covers exactly the pixels the spans moved. A data mark (workspaces,
    /// tray, launcher keystrokes) still owes full through
    /// [`Self::mark_edge_dirty`].
    fn mark_edge_motion(&mut self, edge: Edge) {
        if let Some(index) = EDGES.iter().position(|candidate| *candidate == edge) {
            self.lifecycle[index].mark_dirty();
        }
    }

    /// T10: a clock refresh dirties ONLY the rail strip — the shell's
    /// 10s tick rides this instead of [`Self::mark_dirty`], so the tick
    /// redraws the rail clock and never the three frame strips. The
    /// drawer dashboard's own clock updates at the drawer's next driven
    /// redraw (the drawer repaints on driven instants only).
    pub fn mark_clock_strip_dirty(&mut self) {
        mark_clock_strip_lifecycles(&mut self.lifecycle);
    }

    /// Feeds one configure. Marks the strip draw-able; folds a revealing
    /// configure into the screen size (and re-plans) when the output's
    /// true extents differ from the working assumption — clamped to
    /// `max_screen`, the real output size, so a stale or mismatched echo
    /// can never ratchet the geometry. Returns whether the surface was
    /// ours. `layer_shell`/`shm`/`qh` let a re-plan recreate a strip that
    /// had lost its buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn configure<D>(
        &mut self,
        layer: &LayerSurface,
        new_size: (u32, u32),
        config: &BarConfig,
        max_screen: Option<(u32, u32)>,
        layer_shell: Option<&LayerShell>,
        shm: &Shm,
        qh: &QueueHandle<D>,
    ) -> bool
    where
        D: Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        let Some(index) = self.strip_index(layer) else {
            return false;
        };
        self.lifecycle[index].on_configure();
        let (fill, margins) = self.strips[index]
            .as_ref()
            .map_or(((false, false), (0, 0, 0, 0)), |strip| {
                (
                    (strip.placement.size.0 == 0, strip.placement.size.1 == 0),
                    strip.placement.margins,
                )
            });
        if let Some(screen) =
            adopt_configure_size(self.screen, fill, margins, new_size, max_screen)
        {
            // S27 instrumentation (opt-in): the configure fold's inputs —
            // a wrong adoption here oscillates the whole frame plan.
            crate::perf::perf_line(|| {
                format!(
                    "perf t={} fold {:?} fill={fill:?} echo={new_size:?} margins={margins:?} max={max_screen:?} -> {screen:?}",
                    crate::perf::t(),
                    self.screen
                )
            });
            self.reload(config, screen, self.scale, layer_shell, shm, qh);
        }
        true
    }

    /// Re-plans for a new config (live reload) and/or screen (configure
    /// adoption): same surfaces, re-asserted placement, one redraw each;
    /// strips whose buffer reappears are recreated through `layer_shell`.
    pub fn reload<D>(
        &mut self,
        config: &BarConfig,
        screen: (u32, u32),
        scale: u32,
        layer_shell: Option<&LayerShell>,
        shm: &Shm,
        qh: &QueueHandle<D>,
    ) where
        D: Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        let scale = scale.max(1);
        self.screen = screen;
        self.scale = scale;
        let desktop = &config.document.desktop;
        // T5: a live reload also adopts new motion timings; the drawer
        // state itself (open targets, legs, peek, hover) is preserved.
        self.drawers.reload_motion(desktop.motion.clone());
        let Some((mut logical, mut device, _, _, zones)) = replan(desktop, screen, scale) else {
            // The profile turned off (or degenerate): unmap rather than
            // draw nonsense. A later reload remaps.
            self.hide();
            return;
        };
        // T5: live drawers survive the reload — their measured spans
        // re-apply to the fresh geometry (scale, screen and config may
        // all have moved under an open drawer), so no reload can snap an
        // animation shut.
        if let Some(spans) =
            drawer::frame_spans(desktop, screen, &self.drawer_sizes, &self.drawers)
        {
            apply_drawer_spans(&mut logical, &mut device, &spans, scale);
        }
        let plan = logical.plan();
        let device_plan = scale_plan(&plan, scale);
        let left_inputs_before = self.swap_plan(logical, device, plan, device_plan);
        self.sync_strips(zones, &left_inputs_before, layer_shell, shm, qh);
    }

    /// Replaces the frame's geometries and plans: returns the rail
    /// evidence of the REPLACED plan — its left strip's surface-local
    /// input rects — captured here, BEFORE the assignment, because the
    /// post-loop verdict must compare the actual previous input rects
    /// (a capture after the swap would read the new plan and could never
    /// see a rail move: the published hits would route stale pixels).
    fn swap_plan(
        &mut self,
        logical: FrameGeometry,
        device: FrameGeometry,
        plan: FramePlan,
        device_plan: FramePlan,
    ) -> Vec<(i32, i32, i32, i32)> {
        let left_inputs_before = surface_local_inputs(&self.plan.left);
        self.logical = logical;
        self.device = device;
        self.plan = plan;
        self.device_plan = device_plan;
        left_inputs_before
    }

    /// Syncs the live strips to the CURRENT plan and zones — the one
    /// strip loop shared by reload and the per-frame drawer replans:
    /// unmaps edges whose buffer vanished, re-asserts moved placements,
    /// rebuilds input regions, sizes pools to the CURRENT plan
    /// transactionally (T10: a drawer's open plan grows them, the idle
    /// plan shrinks them back — a same-size replan swaps nothing),
    /// recreates regained edges — and settles the published
    /// rail hits fail-closed (only an unchanged, live, unparked left
    /// strip keeps routing its layout).
    fn sync_strips<D>(
        &mut self,
        zones: [i32; 4],
        left_inputs_before: &[(i32, i32, i32, i32)],
        layer_shell: Option<&LayerShell>,
        shm: &Shm,
        qh: &QueueHandle<D>,
    ) where
        D: Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        // The published rail hits describe the PREVIOUS pixels and input
        // region: they are valid only while the left edge keeps its
        // surface AND its input rects AND its ability to redraw
        // (checked after the strip loop) — a retired, moved or parked
        // rail invalidates them (fail-closed). The previous input rects
        // arrive captured from the replaced plan (see [`Self::swap_plan`]).
        let left_strip_before = self.strips[0].is_some();
        let mut left_parked = false;
        let wanted = wanted_strips(&self.plan);
        for index in 0..EDGES.len() {
            let edge = EDGES[index];
            let strip_plan = plan_edge(&self.plan, edge);
            if !wanted.contains(&edge) {
                // The edge's buffer vanished (re-plan): unmap it. sctk
                // offers no layer-surface destroy; the null-buffer commit
                // unmaps and releases the reservation, and the dropped
                // proxy leaves an inert server-side surface behind.
                if let Some(strip) = self.strips[index].take() {
                    strip.layer.wl_surface().attach(None, 0, 0);
                    // The unmap rides the strip's placement: a valid,
                    // non-zero state (the gate never created anything
                    // else), never the unmap-reset defaults.
                    commit_checked(&strip.layer, strip.placement.anchor, strip.placement.size);
                }
                self.lifecycle[index] = StripLifecycle::new();
                // The page surfaces are gone: no routable pages on a
                // retired edge.
                match edge {
                    Edge::Left => {
                        self.controls_layout = None;
                        self.popout_layout = None;
                    }
                    Edge::Top => {
                        self.dash_layout = None;
                        self.notes_layout = None;
                        self.toast_hits = None;
                    }
                    Edge::Right => {
                        self.session_layout = None;
                        self.osd_layout = None;
                    }
                    Edge::Bottom => {}
                }
                continue;
            }
            let strip_placement = placement(strip_plan.buffer, self.screen, zones[index]);
            match self.strips[index].as_mut() {
                Some(strip) => {
                    if strip.placement != strip_placement {
                        if apply_placement(&strip.layer, &strip_placement) {
                            strip.placement = strip_placement;
                            commit_checked(&strip.layer, strip.placement.anchor, strip.placement.size);
                            self.lifecycle[index].on_request();
                            // S27 instrumentation (opt-in): a layer-surface
                            // resize per animation frame is a configure
                            // round-trip under sway — count them.
                            crate::perf::place_line(
                                &format!("{edge:?}"),
                                strip_placement.size.0,
                                strip_placement.size.1,
                            );
                        } else {
                            eprintln!(
                                "oh-shell desktop: refusing a zero-sized {edge:?} placement"
                            );
                        }
                    }
                    // The input rects may have moved with the plan.
                    if let Some(region) = build_region(&self.compositor, strip_plan) {
                        strip.region = Some(region);
                    }
                    // T10: the pool rides the CURRENT plan, never the
                    // historical maximum. An open drawer grows its edge
                    // transactionally (R4: sctk's resize records the
                    // length before its fallible resize (poisonable), so
                    // a fresh pool is swapped in ONLY on success; failure
                    // parks the strip until a growth attempt succeeds); a
                    // closed drawer swaps back down to the plan's size;
                    // a same-size replan swaps nothing. A failed SHRINK
                    // keeps the oversized pool — it still satisfies the
                    // plan, so the strip never parks for one; a park
                    // latched by an earlier failed growth holds either
                    // way (only a growth revives it).
                    let required = strip_pool_bytes(scale_rect(strip_plan.buffer, self.scale));
                    let pool_before = strip.pool.len();
                    if let PoolResize::Shrink { bytes } = pool_resize(strip.pool.len(), required)
                    {
                        match transactional_shrink(
                            bytes,
                            |target| SlotPool::new(target, shm),
                            |fresh| strip.pool = fresh,
                        ) {
                            // Either way the strip still owes its replan
                            // redraw — the fresh or the kept oversized
                            // pool both satisfy the plan.
                            Ok(()) => {
                                crate::perf::pool_line(&format!("{edge:?}"), pool_before, strip.pool.len());
                                self.lifecycle[index].mark_dirty()
                            }
                            Err(err) => {
                                eprintln!(
                                    "oh-shell desktop: {edge:?} pool shrink failed ({err}); keeping the oversized pool"
                                );
                                self.lifecycle[index].mark_dirty();
                            }
                        }
                    } else {
                        match transactional_growth(
                            strip.pool.len(),
                            required,
                            |target| SlotPool::new(target, shm),
                            |fresh| strip.pool = fresh,
                        ) {
                            GrowthOutcome::Grew => {
                                crate::perf::pool_line(&format!("{edge:?}"), pool_before, strip.pool.len());
                                self.lifecycle[index].reset_for_replan()
                            }
                            GrowthOutcome::Failed => {
                                eprintln!(
                                    "oh-shell desktop: {edge:?} pool growth failed; parked until the next replan"
                                );
                                self.lifecycle[index].on_allocation_failure();
                                // A parked rail cannot redraw its pixels into
                                // agreement with the plan: remember it for the
                                // post-loop rail-hits verdict.
                                left_parked |= park_blinds_rail(edge);
                            }
                            // Capacity already sufficient: a failed latch holds
                            // (ready() gates it) — only a growth can revive.
                            GrowthOutcome::NoGrowth => self.lifecycle[index].mark_dirty(),
                        }
                    }
                }
                None => {
                    // The edge regained its buffer (or its setup failed at
                    // startup): recreate it through the shell's handles.
                    if let Some(layer_shell) = layer_shell {
                        if let Err(reason) =
                            self.open_strip(index, strip_placement, shm, qh, layer_shell)
                        {
                            eprintln!("oh-shell desktop: {edge:?} strip stays unmapped: {reason}");
                        }
                    } else {
                        eprintln!("oh-shell desktop: {edge:?} strip needs a surface but the layer shell is gone");
                    }
                    // A recreated strip's fresh lifecycle is already
                    // awaiting its configure.
                    if self.strips[index].is_none() {
                        self.lifecycle[index].mark_dirty();
                    }
                }
            }
        }
        // F16 T4 (S5): the placement re-asserts above carry geometry only;
        // the shell's one reconciler settles the keyboard after the whole
        // strip loop (pool growth and draw failure included).
        // Retired left edge, moved rail input rects, or a rail parked by
        // a failed pool growth: the old published layout no longer
        // describes what a click hits. An unchanged, live, unparked
        // left edge holds — no churn on a no-op sync.
        let left_holds = rail_hits_hold_after_reload(
            left_strip_before,
            self.strips[0].is_some(),
            &left_inputs_before,
            &surface_local_inputs(&self.plan.left),
            left_parked,
        );
        if !left_holds {
            self.rail_layout = rail_hits_after(RailHitsEvent::Unmapped, self.rail_layout.take());
        }
    }

    /// Unmaps every strip and drops the handles. Used when the profile is
    /// disabled live or the screen turns degenerate; the surfaces cannot
    /// be destroyed (sctk limitation) and stay inert server-side.
    pub fn hide(&mut self) {
        for index in 0..EDGES.len() {
            if let Some(strip) = self.strips[index].take() {
                strip.layer.wl_surface().attach(None, 0, 0);
                // The unmap rides the strip's placement (valid by
                // construction), never the unmap-reset defaults.
                commit_checked(&strip.layer, strip.placement.anchor, strip.placement.size);
            }
            self.lifecycle[index] = StripLifecycle::new();
        }
        // No live rail surface, no routable hits.
        self.rail_layout = rail_hits_after(RailHitsEvent::Unmapped, self.rail_layout.take());
        // No live page surface either: no routable pages anywhere.
        self.dash_layout = None;
        self.controls_layout = None;
        self.notes_layout = None;
        self.toast_hits = None;
        self.session_layout = None;
        self.launcher_layout = None;
        // No routable pointer either: the strips it rode are gone.
        self.pointer_hit = None;
        // The typed state retires with the unmapped drawer (a
        // profile-off reload must not leave a query behind).
        self.launcher_reset();
    }

    /// Draws every ready strip: `paint_strip` (plus `paint_rail` on the
    /// rail, since T6 the chosen tab's dashboard page over the top
    /// strip's carved paper, and since T7 the three panels' pages over
    /// their own strips' carved paper) into the strip's pool, then
    /// damage + input region + commit. A clock-only redraw (the shell's
    /// 10s tick) damages only the painted clock boxes; every other
    /// redraw damages the full strip. The rail's hit-test layout
    /// publishes ONLY through [`rail_hits_after`]: a committed left draw
    /// publishes what it painted, any failed step of a left draw
    /// invalidates (fail-closed — the input region may already carry the
    /// new plan), and every other strip's outcome leaves the published
    /// value untouched. Every page's published hits follow the same rule
    /// through [`page_hits_after`], fed by that page's own strip's draw
    /// truth. Returns whether anything was drawn.
    ///
    /// S27 pacing: `qh` arms each committed strip's frame callback; a
    /// strip whose previous buffer is not yet released holds its dirty
    /// flag for that callback instead of queueing a commit the
    /// compositor cannot latch.
    pub fn draw<D>(
        &mut self,
        engine: &mut TextEngine,
        model: &BarModel,
        config: &BarConfig,
        now: Duration,
        qh: &QueueHandle<D>,
    ) -> bool
    where
        D: CompositorHandler
            + Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<wl_callback::WlCallback, FrameCallbackData>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        let paper = config.theme.bg;
        // Sizes ride the content (F15 T5 S3): since T7 the REAL panels
        // measure — the controls page's level rows and the notification
        // corner's center model (T5's unseen-count proxy is gone).
        // Stored per output; the next `apply_drawers` re-plans the
        // strips over the measured boxes, so an open drawer resizes at
        // its next driven instant instead of mid-frame. Audio rides
        // this contract with no event of its own: a snapshot that
        // moves the controls height (the mic row appearing or hiding)
        // lands in the draw the snapshot already drives — there is no
        // DrawerModelEvent for audio.
        let mut sizes = measured_sizes(model);
        // F15 T8: the launcher measures its LIVE rows (the reference's own
        // depth-at-rows rule) from the typed state; F16 T4: the viewport
        // clamps to the screen (maxShown, fewer on short screens). The T7
        // re-measure contract carries: the drawer resizes at its next
        // driven instant. The page snapshot is OWNED — the strip loop
        // below borrows self mutably for its pools, so no page borrow can
        // live through it.
        let desktop = &config.document.desktop;
        let launcher_snapshot = self.launcher_snapshot(desktop.frame.border);
        (sizes.launcher_width, sizes.launcher_height) = launcher_snapshot.measured();
        // F16 T3: the popout measures its live page the same way — the
        // audio page's device rows, the menu's row count. F16 S9: the box
        // morphs to it (never a jump between pages); a page that cannot
        // render yet (a tray menu before its tree arrives) is suppressed
        // by its readiness bit instead of showing an empty rectangle.
        let popout_content = self.popout_content(model);
        // S14, the invariant at the point of painting: a tray-menu page
        // with no visible row is never shown — whatever dropped the rows
        // (a refused answer, an identity that lost its tree, a level that
        // paints nothing), the box is suppressed here and the readiness
        // bit says so, so no later draw can paint an empty rectangle.
        if matches!(
            self.drawers.popout().current(),
            Some(crate::desktop::popout::Popout::TrayMenu { .. })
        ) && popout_content.is_none()
            && self.drawers.popout().ready()
        {
            self.drawers.set_popout_ready(false, now);
        }
        crate::trace::hover_line(|| {
            let popout = self.drawers.popout();
            format!(
                "[hover] draw current={:?} ready={} showing={} progress={:.2} content={}",
                popout.current(),
                popout.ready(),
                popout.showing(),
                popout.eased(),
                popout_content.is_some(),
            )
        });
        if let Some(content) = &popout_content {
            let (_, page_height) = render_popout::page_size(content);
            self.drawers.set_popout_extent(page_height, now);
            sizes.popout.1 = self.drawers.popout().height_or(page_height);
        }
        // F17 T14: the toast stack's presence and extent follow the model
        // rows the corner will paint — rows present → shown (an opening
        // box keeps its leg), rows gone → closed; the measured depth
        // morphs between draws (the popout's extent rule). The spans use
        // the MORPHED value, so the strip grows at the corner's own pace.
        if model.toasts.is_empty() {
            if self.drawers.toasts().showing() {
                self.drawers.toasts_mut().hide(now);
            }
        } else {
            let depth = controls::measure_toasts(engine, config, &model.toasts);
            self.drawers.toasts_mut().show(now);
            self.drawers.toasts_mut().set_extent(depth, now);
        }
        sizes.toasts_depth = self.drawers.toasts().extent_or(sizes.toasts_depth);
        if sizes != self.drawer_sizes {
            self.drawer_sizes = sizes;
        }
        // F16 S9: the content cross-fade snapshots. A switch (a new popout
        // identity) keeps the outgoing page until the fade settles; a data
        // update of the same page repaints in place.
        let fade = self.drawers.popout().fade();
        let page = self.drawers.popout().current().cloned();
        if self.popout_page != page {
            self.popout_page = page;
            self.popout_outgoing = self.popout_shown.take();
        }
        self.popout_shown = popout_content.clone();
        if fade >= 1.0 {
            self.popout_outgoing = None;
        }
        let popout_outgoing = self.popout_outgoing.clone();
        // F15 T6/T7: the pages paint only while their drawer spans show;
        // read once per draw from the same spans the geometry carries.
        // `None` — an off desktop, or every drawer closed — paints
        // nothing.
        let spans = drawer::frame_spans(
            &config.document.desktop,
            self.screen,
            &self.drawer_sizes,
            &self.drawers,
        );
        self.model_toast_rows = model.toasts.len();
        self.last_draw_now = now;
        let dash_hole = spans.as_ref().and_then(dashboard::dashboard_hole);
        let dash_scale = self.scale as f32;
        // F17 T14: the corner's ownership — the toast stack owns it when
        // rows exist and the notifications drawer is settled shut; any
        // drawer ease (open, peek, mid-close) keeps the center page's
        // own rule. One owner at every instant, the session/osd rule.
        let toasts_own_corner = toasts_own_corner(
            model.toasts.is_empty(),
            self.drawers.eased_depth(drawer::Drawer::Notifications),
        );
        // S27: the damage policy for this sweep. A data-driven mark
        // (`pending_full_damage`) may have changed any static band pixel,
        // so those strips damage fully; an animation tick on a stable
        // plan damages only the band the spans moved in. The flag is
        // restored when a strip holds its repaint for its frame callback
        // (the next sweep must stay full).
        let full_now = std::mem::take(&mut self.pending_full_damage);
        let damage_plan = self.strip_damage_plan(&spans, full_now);
        let mut drew = false;
        for index in 0..EDGES.len() {
            let edge = EDGES[index];
            let mut painted_dash = None;
            let mut painted_controls = None;
            let mut painted_notes = None;
            let mut painted_toasts = None;
            let mut painted_session = None;
            let mut painted_osd = None;
            let mut painted_popout = None;
            let mut strip_draw = StripDrawOutcome::Skipped;
            let outcome = 'draw: {
                let Some(strip) = self.strips[index].as_mut() else {
                    break 'draw RailHitsEvent::Other;
                };
                if !self.lifecycle[index].ready() {
                    break 'draw RailHitsEvent::Other;
                }
                // S27 pacing: this strip's previous buffer is not yet
                // released (the frame callback has not fired). Hold the
                // dirty flag — the callback's sweep redraws — instead of
                // queueing another commit the compositor cannot latch.
                if self.strip_frame_pending[index] {
                    let starved = self.strip_frame_armed[index]
                        .is_some_and(|armed| armed.elapsed() >= FRAME_GATE_MAX_WAIT);
                    if !starved {
                        break 'draw RailHitsEvent::Other;
                    }
                    // The compositor's frame callback is overdue (an idle
                    // output cycles frames only on damage): proceed. The
                    // eventual done releases an already-open gate, a
                    // no-op; the fresh commit takes a fresh slot because
                    // the retained buffer is still in flight.
                    self.strip_frame_pending[index] = false;
                    self.strip_frame_armed[index] = None;
                }
                let device_strip = plan_edge(&self.device_plan, edge);
                let (width, height) = (device_strip.buffer.width, device_strip.buffer.height);
                // S27 instrumentation (opt-in): paint-phase timing covers
                // canvas alloc + frame + pages, up to the shm buffer step.
                let paint_started = std::time::Instant::now();
                let Some(mut pixmap) = tiny_skia::Pixmap::new(width, height) else {
                    self.lifecycle[index].on_allocation_failure();
                    strip_draw = StripDrawOutcome::Failed;
                    eprintln!("oh-shell desktop: cannot allocate the {edge:?} canvas");
                    break 'draw rail_event_for(edge, RailHitsEvent::DrawFailed);
                };
                if !frame::paint_strip(&mut pixmap, &self.device, device_strip, paper) {
                    strip_draw = StripDrawOutcome::Failed;
                    break 'draw rail_event_for(edge, RailHitsEvent::DrawFailed);
                }
                // The rail's layout is PAINTED here but PUBLISHED only on
                // the commit below — never while the pixels are uncertain.
                let painted_rail = (edge == Edge::Left).then(|| {
                    rail::paint_rail(&mut pixmap, engine, model, config, self.scale as f32)
                });
                // F15 T6: the chosen tab's page over the carved paper,
                // clipped to the hole in THIS strip's coordinates (the
                // pixmap's origin rides the strip buffer's left edge; y
                // starts at the screen's top row). No hole paints
                // nothing — and the commit then publishes no page
                // either: a closed drawer has no routable dashboard.
                if edge == Edge::Top {
                    painted_dash = dash_hole.map(|hole| {
                        let strip_x = plan_edge(&self.plan, edge).buffer.x as f32;
                        dashboard::paint_dashboard(
                            &mut pixmap,
                            engine,
                            model,
                            config,
                            self.dash_tab,
                            dashboard_hole_strip_local(hole, strip_x),
                            dash_scale,
                        )
                    });
                    // F15 T7: the notification corner over the carved
                    // top-right — the dashboard's exact convention, the
                    // hole in this strip's coordinates painted directly
                    // (the strip's y origin is the screen's top row, so
                    // the page's top row IS the corner's). A corner that
                    // does not show paints nothing — and neither does the
                    // F17 toast stack, whose ownership blanks the page
                    // (one corner owner at every instant).
                    painted_notes = if toasts_own_corner {
                        None
                    } else {
                        spans.as_ref().and_then(|spans| {
                            let (corner_w, corner_d) = spans.corner;
                            if corner_w <= 0.0 || corner_d <= 0.0 {
                                return None;
                            }
                            let strip_x = plan_edge(&self.plan, edge).buffer.x as f32;
                            let width = self.screen.0 as f32;
                            Some(controls::paint_controls(
                                &mut pixmap,
                                engine,
                                model,
                                config,
                                Panel::Notifications,
                                notes_hole_strip_local((corner_w, corner_d), strip_x, width),
                                dash_scale,
                            ))
                        })
                    };
                    // F17 T14: the toast stack in its owned corner — the
                    // center page's exact hole convention, the published
                    // `(id, rect)` presses ride.
                    painted_toasts = if toasts_own_corner {
                        spans.as_ref().and_then(|spans| {
                            let (corner_w, corner_d) = spans.corner;
                            if corner_w <= 0.0 || corner_d <= 0.0 {
                                return None;
                            }
                            let strip_x = plan_edge(&self.plan, edge).buffer.x as f32;
                            let width = self.screen.0 as f32;
                            Some(controls::paint_toasts(
                                &mut pixmap,
                                engine,
                                &model.toasts,
                                config,
                                notes_hole_strip_local((corner_w, corner_d), strip_x, width),
                                dash_scale,
                            ))
                        })
                    } else {
                        None
                    };
                }
                // F15 T7: the controls page beside the bar and the
                // session page on the right edge. Their boxes ride
                // mid-edge, so the page lands on a scratch at its full
                // measured box and composites masked to the eased shown
                // box ([`paint_edge_page`]); the published layout comes
                // back already strip-local.
                if edge == Edge::Left {
                    painted_controls = spans.as_ref().and_then(|spans| {
                        if spans.left == frame::Span::CLOSED {
                            return None;
                        }
                        let (origin, shown) =
                            controls_page_placement(spans.left, self.logical.rail);
                        let page_size = controls::panel_size(model, Panel::Controls);
                        paint_edge_page(
                            &mut pixmap,
                            engine,
                            model,
                            config,
                            Panel::Controls,
                            origin,
                            shown,
                            page_size,
                            dash_scale,
                        )
                    });
                    // F16 T3: the popout rides the same edge with the
                    // same convention — its page paints only when its own
                    // span shows, and it never shows beside the controls
                    // page's (the geometry carries whichever box is live).
                    painted_popout = spans.as_ref().and_then(|spans| {
                        if spans.popout == frame::Span::CLOSED {
                            return None;
                        }
                        let content = popout_content.as_ref()?;
                        let (origin, shown) =
                            controls_page_placement(spans.popout, self.logical.rail);
                        // The outgoing page fades out under the arriving one
                        // (the reference Loaders' cross-fade).
                        if let Some(outgoing) = &popout_outgoing {
                            let _ = paint_popout_page(
                                &mut pixmap,
                                engine,
                                outgoing,
                                config,
                                origin,
                                shown,
                                dash_scale,
                                1.0 - fade,
                            );
                        }
                        paint_popout_page(
                            &mut pixmap,
                            engine,
                            content,
                            config,
                            origin,
                            shown,
                            dash_scale,
                            fade,
                        )
                    });
                }
                if edge == Edge::Right {
                    painted_session = spans.as_ref().and_then(|spans| {
                        if spans.right == frame::Span::CLOSED {
                            return None;
                        }
                        let buffer = plan_edge(&self.plan, Edge::Right).buffer;
                        let (origin, shown) = session_page_placement(
                            spans.right,
                            (buffer.x, buffer.y),
                            self.screen.0 as f32,
                            self.scale,
                        );
                        let page_size = controls::panel_size(model, Panel::Session);
                        paint_edge_page(
                            &mut pixmap,
                            engine,
                            model,
                            config,
                            Panel::Session,
                            origin,
                            shown,
                            page_size,
                            dash_scale,
                        )
                    });
                    // F16 S7: the OSD panel rides the same edge with the
                    // same convention — its page paints only when its own
                    // span shows, and it never shows beside the session's.
                    painted_osd = spans.as_ref().and_then(|spans| {
                        if spans.osd == frame::Span::CLOSED {
                            return None;
                        }
                        let buffer = plan_edge(&self.plan, Edge::Right).buffer;
                        let (origin, shown) = osd_page_placement(
                            spans.osd,
                            (buffer.x, buffer.y),
                            self.screen.0 as f32,
                            self.scale,
                        );
                        let page_size = controls::panel_size(model, Panel::Osd);
                        paint_edge_page(
                            &mut pixmap,
                            engine,
                            model,
                            config,
                            Panel::Osd,
                            origin,
                            shown,
                            page_size,
                            dash_scale,
                        )
                    });
                }
                let stride = (width * 4) as i32;
                // T10: single-copy redraw — a clock-only redraw damages
                // just the painted clock boxes (the rest of the strip's
                // pixels are identical to the committed frame — nothing
                // but the time string changed since it); every other
                // redraw damages the full strip exactly as before, and
                // so does a clock draw with no confident clock box.
                // S27: every other redraw damages the precomputed plan —
                // the full strip for data changes, arm and settle resizes,
                // scrim fades and idle redraws; the animation band (the
                // union of the shown span boxes of the two ticks, grown by
                // the shadow reach) for pure motion ticks.
                let damage = if edge == Edge::Left && self.lifecycle[index].clock_only_draw() {
                    clock_damage_rects(painted_rail.as_ref(), self.scale, device_strip.buffer)
                        .unwrap_or_else(|| vec![(0, 0, width as i32, height as i32)])
                } else {
                    damage_plan[index]
                        .clone()
                        .unwrap_or_else(|| vec![(0, 0, width as i32, height as i32)])
                };
                let buf_started = std::time::Instant::now();
                // S27: reuse the strip's shm buffer when its slot has been
                // released and the size is unchanged — a steady state stops
                // allocating slots (the pool file stops growing under
                // wlroots). A held or resized strip allocates as before.
                // The buffer is stored back into the strip after the
                // commit (sctk buffers are not cloned; the slot refcount
                // rides the one handle).
                let retained = strip.canvas.take();
                let size_matches = strip.canvas_size == (width as i32, height as i32);
                let reused;
                let buffer;
                let canvas;
                match retained {
                    Some(held) if size_matches && held.height() == height as i32 => {
                        match strip.pool.canvas(&held) {
                            Some(bytes) => {
                                reused = true;
                                buffer = held;
                                canvas = bytes;
                            }
                            None => {
                                // Still in flight: a fresh slot (the pace
                                // gate above makes this rare). The held
                                // buffer goes back for its release.
                                strip.canvas = Some(held);
                                let Ok((fresh, bytes)) =
                                    strip.pool.create_buffer(
                                        width as i32,
                                        height as i32,
                                        stride,
                                        wl_shm::Format::Argb8888,
                                    ) else {
                                        self.lifecycle[index].on_allocation_failure();
                                        strip_draw = StripDrawOutcome::Failed;
                                        eprintln!("oh-shell desktop: cannot create {edge:?} buffer");
                                        break 'draw rail_event_for(edge, RailHitsEvent::DrawFailed);
                                    };
                                reused = false;
                                buffer = fresh;
                                canvas = bytes;
                            }
                        }
                    }
                    held => {
                        // Different size (arm or settle): the old slot
                        // retires with the drop.
                        drop(held);
                        strip.canvas_size = (width as i32, height as i32);
                        let Ok((fresh, bytes)) =
                            strip.pool.create_buffer(
                                width as i32,
                                height as i32,
                                stride,
                                wl_shm::Format::Argb8888,
                            ) else {
                                self.lifecycle[index].on_allocation_failure();
                                strip_draw = StripDrawOutcome::Failed;
                                eprintln!("oh-shell desktop: cannot create {edge:?} buffer");
                                break 'draw rail_event_for(edge, RailHitsEvent::DrawFailed);
                            };
                        reused = false;
                        buffer = fresh;
                        canvas = bytes;
                    }
                }
                let paint_us = paint_started.elapsed().as_micros();
                let copy_started = std::time::Instant::now();
                render_rgba_to_bgra(pixmap.data(), canvas);
                let copy_us = copy_started.elapsed().as_micros();
                let surface = strip.layer.wl_surface();
                surface.set_buffer_scale(self.scale as i32);
                for (dx, dy, dw, dh) in &damage {
                    surface.damage_buffer(*dx, *dy, *dw, *dh);
                }
                if let Some(region) = strip.region.as_ref() {
                    surface.set_input_region(Some(region.wl_region()));
                }
                if let Err(err) = buffer.attach_to(surface) {
                    self.lifecycle[index].on_allocation_failure();
                    strip_draw = StripDrawOutcome::Failed;
                    eprintln!("oh-shell desktop: cannot attach {edge:?} buffer: {err}");
                    break 'draw rail_event_for(edge, RailHitsEvent::DrawFailed);
                }
                // S27: the painted buffer rides back onto the strip (the
                // slot refcount keeps it alive through the compositor's
                // release; the next draw reuses it in place). The strip's
                // damage baseline is the spans this commit encoded.
                strip.canvas = Some(buffer);
                commit_checked(&strip.layer, strip.placement.anchor, strip.placement.size);
                // S27 pacing: arm the frame callback BEFORE the commit's
                // release can land and hold the gate — the next draw of
                // this strip waits for the compositor's frame instead of
                // queueing buffers at the timer's cadence (the bars' own
                // rule).
                surface.frame(qh, FrameCallbackData(surface.clone()));
                self.strip_frame_pending[index] = true;
                self.strip_frame_armed[index] = Some(std::time::Instant::now());
                self.painted_buffers[index] = (width, height);
                self.painted_spans[index] = spans.clone();
                // The strip's damage baseline is the spans this commit
                // encoded — set only after the commit succeeded (a failed
                // commit leaves the old pixels, and the old baseline).
                // S27 instrumentation (opt-in): one line per committed strip
                // draw — paint/copy/buf timings, damage pixels, pool bytes.
                let buf_us = buf_started.elapsed().as_micros();
                let damage_px: u64 = damage
                    .iter()
                    .map(|(_, _, w, h)| u64::try_from(*w).unwrap_or(0) * u64::try_from(*h).unwrap_or(0))
                    .sum();
                let full_damage = damage.len() == 1
                    && damage[0] == (0, 0, width as i32, height as i32);
                crate::perf::draw_line(
                    &format!("{edge:?}"),
                    width,
                    height,
                    paint_us,
                    copy_us,
                    buf_us,
                    damage_px,
                    full_damage,
                    strip.pool.len(),
                );
                self.lifecycle[index].drawn();
                drew = true;
                strip_draw = StripDrawOutcome::Committed;
                break 'draw match painted_rail {
                    Some(layout) => RailHitsEvent::Committed(layout),
                    None => RailHitsEvent::Other,
                };
            };
            self.rail_layout = rail_hits_after(outcome, self.rail_layout.take());
            // F15 T6/T7: every page's published hits follow its OWN
            // strip's draw truth — another edge's draw (or failure) is no
            // evidence about the page (the rail's rail_event_for rule,
            // mirrored): a committed draw publishes exactly what was
            // painted, a failed draw blinds, a skipped draw holds.
            match edge {
                Edge::Left => {
                    self.controls_layout =
                        page_hits_after(strip_draw, painted_controls, self.controls_layout.take());
                    self.popout_layout =
                        page_hits_after(strip_draw, painted_popout, self.popout_layout.take());
                }
                Edge::Top => {
                    self.dash_layout =
                        page_hits_after(strip_draw, painted_dash, self.dash_layout.take());
                    self.notes_layout =
                        page_hits_after(strip_draw, painted_notes, self.notes_layout.take());
                    self.toast_hits =
                        page_hits_after(strip_draw, painted_toasts, self.toast_hits.take());
                }
                Edge::Right => {
                    self.session_layout =
                        page_hits_after(strip_draw, painted_session, self.session_layout.take());
                    self.osd_layout =
                        page_hits_after(strip_draw, painted_osd, self.osd_layout.take());
                }
                // The launcher page lives on its own surface now.
                Edge::Bottom => {}
            }
        }
        // S27: the last sweep's spans (motion marking) and, at each
        // commit site, that strip's own baseline. A held strip repaints
        // on release from its own older baseline — the band then covers
        // every tick the hold skipped; no full-damage restore needed.
        self.last_swept_spans = spans;
        self.painted_scrim = spans
            .as_ref()
            .map(|spans| session_scrim_fraction(&spans.right))
            .unwrap_or(0.0);
        drew
    }

    /// The per-strip damage rectangles for one sweep (S27). Full strip
    /// when: a data change is pending (`full`), the committed buffer
    /// resized (arm or settle), the scrim fraction moved (the alpha
    /// animates across the whole wallpaper area), the spans did not move
    /// since the last commit (a data-driven redraw — any static band
    /// pixel may have changed), or there is no committed baseline yet.
    /// Otherwise — a pure animation tick on a stable plan — the band is
    /// the union of the two ticks' span boxes grown by the shadow reach.
    /// Rects are DEVICE px, clipped into the strip's buffer.
    fn strip_damage_plan(
        &self,
        spans: &Option<drawer::DrawerSpans>,
        full: bool,
    ) -> [Option<Vec<(i32, i32, i32, i32)>>; 4] {
        let mut plan = [const { None }; 4];
        let Some(spans) = spans else {
            return plan; // no spans: the draw paints nothing per edge
        };
        let scrim = session_scrim_fraction(&spans.right);
        for index in 0..EDGES.len() {
            let edge = EDGES[index];
            let device_strip = plan_edge(&self.device_plan, edge);
            let (width, height) = (device_strip.buffer.width, device_strip.buffer.height);
            if width == 0 || height == 0 {
                continue;
            }
            let buffer_changed = self.painted_buffers[index] != (width, height);
            let Some(painted) = self.painted_spans[index].as_ref() else {
                plan[index] = Some(vec![(0, 0, width as i32, height as i32)]);
                continue;
            };
            // This strip's OWN edges since its own last commit. A strip
            // held by its frame gate repaints from a baseline one or more
            // ticks old — the band then covers every skipped tick, which
            // is why a hold owes NO full-damage restore.
            let strip_moved = match edge {
                frame::Edge::Top => {
                    painted.top != spans.top || painted.corner != spans.corner
                }
                frame::Edge::Left => {
                    painted.left != spans.left || painted.popout != spans.popout
                }
                frame::Edge::Right => {
                    painted.right != spans.right || painted.osd != spans.osd
                }
                frame::Edge::Bottom => {
                    painted.bottom != spans.bottom
                        || (painted.bottom != frame::Span::CLOSED
                            && painted.bottom_radius != spans.bottom_radius)
                }
            } || self.painted_scrim != scrim;
            if full || buffer_changed || !strip_moved {
                plan[index] = Some(vec![(0, 0, width as i32, height as i32)]);
                continue;
            }
            let Some(band) = spans_band(painted, spans, edge, self.screen) else {
                // Nothing of this edge moved in either tick: a narrow
                // empty damage (the strip only commits when dirty).
                plan[index] = Some(vec![(0, 0, 1, 1)]);
                continue;
            };
            let reach = (frame::SHADOW_REACH + 1.0) * self.scale.max(1) as f32;
            let band = grow_rect_device(band, self.scale.max(1), reach);
            let clipped = intersect_rect(band, device_strip.buffer);
            plan[index] = Some(match clipped {
                Some(rect) => vec![(rect.x, rect.y, rect.width as i32, rect.height as i32)],
                None => vec![(0, 0, width as i32, height as i32)],
            });
        }
        plan
    }

    /// Adopts the identity of the output a strip's surface entered
    /// (compositor-chosen frames start nameless; the shell records the
    /// resolved proxy + config name exactly like the bars do) and marks
    /// the frame dirty: its workspace set may differ per output.
    pub fn adopt_output(&mut self, output: wl_output::WlOutput, output_name: Option<String>) {
        self.output = Some(output);
        self.output_name = output_name;
        self.mark_dirty();
    }

    fn strip_index(&self, layer: &LayerSurface) -> Option<usize> {
        self.strips
            .iter()
            .position(|strip| strip.as_ref().is_some_and(|strip| strip.layer == *layer))
    }

    /// Releases one strip's frame-callback gate (S27 pacing): the
    /// compositor consumed the frame; the strip may commit again. The
    /// dirty flag stays — the sweep decides whether pixels are owed.
    pub fn release_strip_frame(&mut self, surface: &wl_surface::WlSurface) {
        for (index, strip) in self.strips.iter().enumerate() {
            if strip
                .as_ref()
                .is_some_and(|strip| strip.layer.wl_surface() == surface)
            {
                self.strip_frame_pending[index] = false;
                self.strip_frame_armed[index] = None;
                return;
            }
        }
    }
}

/// F16 T4/T5: the typed launcher page's owned snapshot for one draw (see
/// [`DesktopFrame::launcher_snapshot`]) — the app page (T4) or the
/// wallpaper carousel (S6), never both.
enum LauncherSnapshot {
    Apps {
        rows: Vec<LauncherEntry>,
        query: String,
        selected: Option<usize>,
        first_row: usize,
        viewport: usize,
    },
    Wallpaper {
        entries: Vec<WallpaperThumb>,
        query: String,
        selected: usize,
        width: f32,
        dir: String,
    },
}

impl LauncherSnapshot {
    /// The page's measured `(width, height)`: the app page is the pinned
    /// WIDTH × depth-at-rows; the carousel grows with its visible path.
    fn measured(&self) -> (f32, f32) {
        match self {
            LauncherSnapshot::Apps { rows, viewport, .. } => (
                launcher::WIDTH,
                launcher::measured_height(rows.len().min(*viewport.max(&1)).max(1)),
            ),
            LauncherSnapshot::Wallpaper { width, .. } => {
                (*width, launcher::measured_wallpaper_height())
            }
        }
    }

    /// The painter's borrowed app page view (apps only — the caller
    /// dispatches on the snapshot kind first).
    fn page(&self) -> LauncherPage<'_> {
        match self {
            LauncherSnapshot::Apps { rows, query, selected, first_row, viewport } => LauncherPage {
                rows,
                query,
                selected: *selected,
                first_row: *first_row,
                viewport: *viewport,
            },
            LauncherSnapshot::Wallpaper { .. } => unreachable!("dispatch on Apps first"),
        }
    }
}

/// Re-asserts a placement request on the layer surface (all `set_*`
/// requests are double-buffered surface state, applied on commit).
/// Keyboard interactivity is deliberately absent: the one grab reconciler
/// owns it, so a placement re-assert can never silently drop or steal it.
/// Returns false, sending nothing, when the request violates the one
/// layer-surface rule ([`layer_request`]).
fn apply_placement(layer: &LayerSurface, placement: &Placement) -> bool {
    let Some((anchor, size)) = layer_request(placement.anchor, placement.size) else {
        return false;
    };
    layer.set_anchor(anchor);
    // SCTK order: (top, right, bottom, left).
    let (top, right, bottom, left) = placement.margins;
    layer.set_margin(top, right, bottom, left);
    layer.set_size(size.0, size.1);
    layer.set_exclusive_zone(placement.exclusive_zone);
    true
}

/// The one layer-surface commit rule (F16 live crash): a size with a zero
/// dimension is only ever committed with BOTH matching anchors, and a
/// zero-sized request is never committed against a partial anchor set.
/// Returns the request a commit may carry, or `None` when it must be
/// skipped. [`placement`] is safe by construction; this is the commit-site
/// backstop for every strip creation, drawer re-plan and recreation.
pub fn layer_request(anchor: Anchor, size: (u32, u32)) -> Option<(Anchor, (u32, u32))> {
    let width_ok = size.0 > 0 || anchor.contains(Anchor::LEFT | Anchor::RIGHT);
    let height_ok = size.1 > 0 || anchor.contains(Anchor::TOP | Anchor::BOTTOM);
    (width_ok && height_ok).then_some((anchor, size))
}

/// The one layer-surface commit funnel (F16 ac0f5fc generalized, F17
/// L32): every layer-surface commit in the shell goes through here
/// with the anchor and size its pending state carries. A commit whose
/// width (height) is zero without both left+right (top+bottom)
/// anchors is a compositor protocol error that kills the event loop —
/// the live crash class — so it is refused here instead, and the
/// offending state logged. Returns whether the commit was sent.
pub fn commit_checked(layer: &LayerSurface, anchor: Anchor, size: (u32, u32)) -> bool {
    // The one rule, inline and verbatim (the tripwire test pins this
    // wording across every funnel): [`layer_request`] stays the
    // placement-time validator, this is the commit-time gate.
    let width_ok = size.0 > 0 || anchor.contains(Anchor::LEFT | Anchor::RIGHT);
    let height_ok = size.1 > 0 || anchor.contains(Anchor::TOP | Anchor::BOTTOM);
    if !(width_ok && height_ok) {
        eprintln!(
            "oh-shell: refusing a layer-surface commit at {}x{} without both opposite anchors",
            size.0, size.1
        );
        return false;
    }
    layer.commit();
    true
}

/// Builds a strip's input region from its surface-local rects.
fn build_region(compositor: &CompositorState, strip: &StripPlan) -> Option<Region> {
    let region = Region::new(compositor).ok()?;
    for (x, y, width, height) in surface_local_inputs(strip) {
        region.add(x, y, width, height);
    }
    Some(region)
}

/// The `tiny_skia` RGBA → shm BGRA row conversion. `render.rs`'s copy
/// stays there — this module keeps its painting helpers local, like
/// `osd/window.rs`, so nothing else of the shell's render pipeline is
/// pulled into the desktop surface path.
fn render_rgba_to_bgra(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

/// Placeholder geometry for an inert frame (disabled or degenerate
/// profile): one-pixel extents, an empty plan; nothing maps and every
/// call no-ops.
fn inert_geometry() -> FrameGeometry {
    FrameGeometry::from_config(&DesktopConfig::default(), 1, 1)
        .expect("a one-pixel screen always yields geometry")
}

fn inert_plan() -> FramePlan {
    inert_geometry().plan()
}

// ---------------------------------------------------------------------------
// Drawer pointer routing (F15 T5): the pure decision layer
// ---------------------------------------------------------------------------

/// What the pointer last rode on a frame's strips: a hot-edge band
/// (resting on the frame, no drawer under it) or shown drawer contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawerHit {
    Edge(drawer::Drawer),
    Contents(drawer::Drawer),
}

impl DrawerHit {
    /// The drawer this hit concerns.
    fn drawer(self) -> drawer::Drawer {
        match self {
            DrawerHit::Edge(d) | DrawerHit::Contents(d) => d,
        }
    }
}

/// One decided pointer transition; the caller applies it onto
/// [`DrawerState`] at its own instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawerPointerEvent {
    /// Peek the drawer (the reference's hot-edge `peek()`).
    EdgeEnter(drawer::Drawer),
    /// Cancel a still-peeked drawer's armed leave (the pointer is back
    /// on its edge; the reference's re-peek, minus the close/reopen
    /// churn).
    KeepPeek(drawer::Drawer),
    /// Arm the leave grace (the pointer left a peeked edge or drawer).
    EdgeLeave(drawer::Drawer),
    /// Set the drawer's contents hover (the reference's `hovered`).
    Hover(drawer::Drawer, bool),
}

/// The drawer the pointer is over at an output-space `point` (logical
/// px): shown contents first — containment owns the pointer wherever
/// they show, the frame band included — then the hot-edge band. `None`
/// is plain frame or wallpaper. With `hot_edges` off the zones vanish;
/// drawers still hover. Pure so the routing tests run without Wayland.
fn drawer_hit_at(
    desktop: &DesktopConfig,
    screen: (u32, u32),
    sizes: &DrawerSizes,
    state: &DrawerState,
    point: (f32, f32),
) -> Option<DrawerHit> {
    let spans = drawer::frame_spans(desktop, screen, sizes, state)?;
    if let Some(d) = drawer::drawer_at(&spans, screen, point) {
        return Some(DrawerHit::Contents(d));
    }
    let triggers = drawer::hot_edge_triggers(desktop, screen, sizes);
    drawer::edge_drawer_at(&triggers, screen, desktop.frame.border, point).map(DrawerHit::Edge)
}

/// The routing decision, pure so tests pin it without Wayland: `prev`
/// is the hit this frame last routed, `next` the hit under the fresh
/// pointer position (`None` = gone). Events apply in order. The rules:
///
/// - an identical re-hit decides nothing — a resting pointer or a
///   wiggle never re-fires, re-arms or resets a grace;
/// - arriving on a hot edge peeks it (the model refuses while a modal
///   drawer holds the screen) or, when that drawer already is the peek,
///   only cancels an armed leave — the reference's re-peek without the
///   close/reopen churn;
/// - arriving on shown contents hovers it (cancels the grace);
/// - leaving arms the grace once: the edge decision first (it is
///   conditional on the hover memory), then the hover clears — a stale
///   hover from an earlier route never survives, so a later edge leave
///   is never blocked by it and never re-arms over an armed deadline.
/// F17 T14: the published toast hit under a strip-local point — pure so
/// the offline tests pin the containment rule without a live frame.
fn toast_hit_at(hits: &[(u32, (f32, f32, f32, f32))], x: f32, y: f32) -> Option<u32> {
    hits.iter()
        .find(|(_, rect)| {
            let (rx, ry, rw, rh) = *rect;
            x >= rx && x <= rx + rw && y >= ry && y <= ry + rh
        })
        .map(|(id, _)| *id)
}

/// F17 T14: the corner's ownership decision — the toast stack owns it
/// when rows exist and the notifications drawer is settled shut; any
/// drawer ease keeps the center page's own rule. Pure so tests pin it.
fn toasts_own_corner(rows_empty: bool, notes_eased: f32) -> bool {
    !rows_empty && notes_eased <= 0.0
}

fn drawer_pointer_events(
    state: &DrawerState,
    prev: Option<DrawerHit>,
    next: Option<DrawerHit>,
) -> Vec<DrawerPointerEvent> {
    if prev.is_some() && prev == next {
        return Vec::new();
    }
    let mut events = Vec::new();
    match next {
        Some(hit) => {
            let drawer = hit.drawer();
            match hit {
                DrawerHit::Edge(d) => {
                    if state.peeked() == Some(d) {
                        events.push(DrawerPointerEvent::KeepPeek(d));
                    } else {
                        events.push(DrawerPointerEvent::EdgeEnter(d));
                    }
                }
                DrawerHit::Contents(d) => {
                    if !state.hovered(d) {
                        events.push(DrawerPointerEvent::Hover(d, true));
                    }
                }
            }
            // Only the hit drawer may keep a hover.
            for other in drawer::Drawer::ALL {
                if other != drawer && state.hovered(other) {
                    events.push(DrawerPointerEvent::Hover(other, false));
                }
            }
        }
        None => {
            if let Some(DrawerHit::Edge(d)) = prev {
                if !state.hovered(d) {
                    events.push(DrawerPointerEvent::EdgeLeave(d));
                }
            }
            for other in drawer::Drawer::ALL {
                if state.hovered(other) {
                    events.push(DrawerPointerEvent::Hover(other, false));
                }
            }
        }
    }
    events
}

// ---------------------------------------------------------------------------
// Tests: the policies this unit's surfaces are built from (written first;
// the implementations above start as stubs so the RED run shows the
// intended failures, not compile noise).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::render::rail::RailItem;
    use std::time::Duration;

    /// The Ink preset's frame geometry for a 1920×1080 logical screen.
    fn preset_geometry() -> FrameGeometry {
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        FrameGeometry::from_config(&doc.desktop, 1920, 1080).expect("the preset plans")
    }

    fn preset_plan() -> FramePlan {
        preset_geometry().plan()
    }

    fn scale_one_config() -> DesktopConfig {
        crate::desktop::profile::document().expect("the Ink preset parses").desktop
    }

    #[test]
    fn every_strip_fills_its_rect_through_margins() {
        let plan = preset_plan();
        for edge in EDGES {
            let strip = plan_edge(&plan, edge);
            let p = placement(strip.buffer, (1920, 1080), -1);
            let all = smithay_client_toolkit::shell::wlr_layer::Anchor::all();
            assert_eq!(p.anchor, all, "{edge:?}: fill idiom anchors all four edges");
            assert_eq!(p.size, (0, 0), "{edge:?}: both axes fill between margins");
            // SCTK/protocol order: (top, right, bottom, left).
            let (t, r, b, l) = p.margins;
            assert_eq!(t, strip.buffer.y, "{edge:?}: top inset");
            assert_eq!(l, strip.buffer.x, "{edge:?}: left inset");
            assert_eq!(
                r,
                1920i32 - strip.buffer.x - strip.buffer.width as i32,
                "{edge:?}: right inset"
            );
            assert_eq!(
                b,
                1080i32 - strip.buffer.y - strip.buffer.height as i32,
                "{edge:?}: bottom inset"
            );
            assert_eq!(p.exclusive_zone, -1, "{edge:?}: strips never reserve");
        }
    }

    #[test]
    fn a_degenerate_rail_falls_back_to_the_fill_idiom() {
        // F16 live crash class: a zero-width rail with a bottom-only anchor
        // is a layer-shell protocol error at commit. With no width there is
        // no exclusive zone to accumulate either, so the fill idiom (all
        // anchors, zero size, margins carrying the rect) is both valid and
        // exact: the margins still describe the same rect.
        use smithay_client_toolkit::shell::wlr_layer::Anchor;
        for rect in [
            PixelRect { x: 0, y: 0, width: 0, height: 0 },
            PixelRect { x: 0, y: 120, width: 0, height: 800 },
        ] {
            let p = placement(rect, (1920, 1080), 60);
            assert_eq!(p.anchor, Anchor::all(), "{rect:?}: every zero axis is anchored");
            assert_eq!(p.size, (0, 0), "{rect:?}: fill between margins");
        }
    }

    #[test]
    fn a_commit_request_never_carries_an_unanchored_zero_axis() {
        use smithay_client_toolkit::shell::wlr_layer::Anchor;
        assert_eq!(layer_request(Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, (0, 0)), None);
        assert_eq!(layer_request(Anchor::all(), (0, 0)), Some((Anchor::all(), (0, 0))));
        assert_eq!(
            layer_request(Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, (60, 0)),
            Some((Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, (60, 0))),
            "the rail's explicit width fills vertically between top and bottom"
        );
        // Every production placement satisfies the rule by construction.
        for edge_rect in [
            PixelRect { x: 0, y: 0, width: 0, height: 0 },
            PixelRect { x: 0, y: 100, width: 0, height: 800 },
            PixelRect { x: 0, y: 0, width: 60, height: 1080 },
            PixelRect { x: 60, y: 0, width: 1200, height: 40 },
        ] {
            for zone in [-1, 60] {
                let p = placement(edge_rect, (1920, 1080), zone);
                assert!(layer_request(p.anchor, p.size).is_some(), "{p:?} violates the rule");
            }
        }
    }

    #[test]
    fn the_rail_anchors_one_horizontal_edge_with_explicit_width() {
        // wlroots only accumulates an exclusive zone for an axis anchored
        // to a single edge — all-four anchoring silently voids the 60 px
        // reservation. The rail therefore anchors LEFT+TOP+BOTTOM with an
        // explicit width, margins 0 (so the reserve is exactly the zone).
        let geometry = preset_geometry();
        let plan = preset_plan();
        let zone = exclusive_zones(geometry.reservations())[0];
        assert_eq!(zone, 60, "the preset rail reserves its configured width");
        let p = placement(plan.left.buffer, (1920, 1080), zone);
        use smithay_client_toolkit::shell::wlr_layer::Anchor;
        assert_eq!(p.anchor, Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM);
        assert_eq!(p.size, (plan.left.buffer.width as u32, 0), "explicit width, vertical fill");
        // Generic rect insets in protocol order; on the LEFT-anchored
        // explicit-width surface the right inset is ignored by the
        // protocol (only the anchored edge's margin applies).
        assert_eq!(p.margins.0, 0, "rail hugs the top edge");
        assert_eq!(p.margins.2, 0, "rail fills the full height");
        assert_eq!(p.margins.3, 0, "rail hugs the left edge");
        assert_eq!(
            p.margins.1,
            1920 - plan.left.buffer.width as i32,
            "right inset clears the screen"
        );
        assert_eq!(p.exclusive_zone, 60);
    }

    #[test]
    fn only_the_rail_reserves_space() {
        let geometry = preset_geometry();
        let zones = exclusive_zones(geometry.reservations());
        assert_eq!(zones[0], geometry.rail as i32, "rail reserves its width");
        for zone in &zones[1..] {
            assert_eq!(*zone, -1, "frame strips reserve nothing");
        }
    }

    #[test]
    fn rail_hits_publish_only_after_a_committed_left_draw() {
        // F15 T4 verifier fix: the hit-test layout may only go live once
        // the pixels carrying it are committed — a painted-but-uncommitted
        // layout must never route.
        let painted = RailLayout { width: 60.0, height: 1080.0, items: Vec::new() };
        assert_eq!(
            rail_hits_after(RailHitsEvent::Committed(painted.clone()), None),
            Some(painted.clone()),
            "a committed draw publishes what it painted"
        );
        // A failed draw invalidates what was published: the strip parked
        // and the pixels are stale while the input region may already be
        // the new plan — a stale layout must not route clicks.
        let stale = Some(RailLayout { width: 60.0, height: 1080.0, items: Vec::new() });
        assert_eq!(rail_hits_after(RailHitsEvent::DrawFailed, stale), None);
    }

    #[test]
    fn rail_hits_invalidate_on_unmap_and_hold_without_new_evidence() {
        let published = Some(RailLayout { width: 60.0, height: 1080.0, items: Vec::new() });
        // Removed surface: a retired/hidden rail routes nothing.
        assert_eq!(rail_hits_after(RailHitsEvent::Unmapped, published.clone()), None);
        // Individual rail: another edge's draw (or a skipped strip) never
        // touches the rail's published hits — and never invents one.
        assert_eq!(rail_hits_after(RailHitsEvent::Other, published.clone()), published.clone());
        assert_eq!(rail_hits_after(RailHitsEvent::Other, None), None);
    }

    // -----------------------------------------------------------------
    // F15 T6: the dashboard page's published hits
    // -----------------------------------------------------------------

    use crate::audio::{AudioState, DeviceState};
    use crate::media::{PlaybackStatus, PlayerState, TrackMeta};

    fn dash_config() -> BarConfig {
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        BarConfig::new(doc).expect("the preset resolves")
    }

    fn dash_device(volume: f64, muted: bool) -> DeviceState {
        DeviceState {
            name: Some("test".into()),
            volume: Some(volume),
            muted,
            available: true,
            reason: None,
        }
    }

    /// A quiet model with one drawn player — enough for the header and
    /// the media card to paint real state.
    fn dash_model() -> BarModel {
        BarModel {
system: None,
            workspaces: Vec::new(),
            focused_app: String::new(),
            focused_app_title: String::new(),
            focused_app_icon: None,
            today: Some((2026, 12, 4)),
            notif_unseen: 0,
            notif_center: None,
            time_text: "10:30".into(),
            date_text: "vie 4 dic".into(),
            popup_open: false,
            brightness: 100.0,
            hover_hora: false,
            hover_button: None,
            tray: Vec::new(),
            audio: AudioState {
                output: dash_device(0.75, false),
                mic: dash_device(0.5, true),
                ..Default::default()
            },
            media: vec![PlayerState {
                identity: "mpd".into(),
                bus_name: "org.mpris.MediaPlayer2.mpd".into(),
                owner: ":1.2".into(),
                status: PlaybackStatus::Playing,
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

    #[test]
    fn dash_hits_publish_exactly_the_committed_page() {
        // A committed top draw publishes exactly what it painted — never
        // a guess, the same fail-closed rule the rail's hits follow.
        let painted = Some(DashLayout::default());
        assert_eq!(
            page_hits_after(StripDrawOutcome::Committed, painted.clone(), None),
            painted,
            "a committed draw publishes what it painted"
        );
        // A commit with no page (the hole had closed) publishes nothing:
        // a closed drawer has no routable dashboard.
        let stale = Some(DashLayout::default());
        assert_eq!(
            page_hits_after(StripDrawOutcome::Committed, None, stale.clone()),
            None,
            "a closed drawer's commit blinds the page"
        );
        // A failed draw invalidates even a fresh painting: the pixels
        // did not commit while the input region may already carry the
        // new plan, so a stale page must never route clicks.
        assert_eq!(
            page_hits_after(StripDrawOutcome::Failed, painted.clone(), stale.clone()),
            None
        );
        assert_eq!(page_hits_after(StripDrawOutcome::Failed, None, stale.clone()), None);
        // A skipped draw holds: the strip still shows its last committed
        // pixels, so its published page stays routable (no churn).
        assert_eq!(
            page_hits_after(StripDrawOutcome::Skipped, None, stale.clone()),
            stale
        );
        assert_eq!(page_hits_after(StripDrawOutcome::Skipped, painted, None), None);
    }

    #[test]
    fn panel_hits_follow_their_own_strip_draw_truth() {
        // F15 T7: the panels' pages share the dashboard's exact publish
        // rule (one generic rule, every layout type) — a committed draw
        // publishes what it painted, a failed draw blinds, a skipped
        // draw holds.
        let painted = Some(ControlsLayout::default());
        assert_eq!(
            page_hits_after(StripDrawOutcome::Committed, painted.clone(), None),
            painted,
            "a committed page publishes what it painted"
        );
        let stale = Some(ControlsLayout::default());
        assert_eq!(
            page_hits_after(StripDrawOutcome::Failed, Some(ControlsLayout::default()), stale),
            None,
            "a failed page draw blinds its published hits"
        );
        let held = Some(ControlsLayout::default());
        assert_eq!(
            page_hits_after(StripDrawOutcome::Skipped, None, held.clone()),
            held,
            "a skipped draw holds the last committed page"
        );
    }

    // -----------------------------------------------------------------
    // F15 T7: the panels' pages — placements, slots, offline rehearsals
    // -----------------------------------------------------------------

    use crate::render::{CenterRow, NotifCenterModel};

    /// A model with the full center (two rows), a live sink and mic,
    /// 60% brightness — everything the panels can show.
    fn panels_model() -> BarModel {
        let mut model = dash_model();
        model.brightness = 60.0;
        model.notif_center = Some(NotifCenterModel {
            dnd: false,
            rows: vec![
                CenterRow {
                    summary: "Calendar".into(),
                    detail: "calendar · Ink study".into(),
                    when: "ahora".into(),
                },
                CenterRow {
                    summary: "Music".into(),
                    detail: "music · Rain".into(),
                    when: "hace 5 min".into(),
                },
            ],
        });
        model
    }

    /// Opens one drawer settled at full depth on the preset profile.
    fn settled_spans(drawer: drawer::Drawer) -> DrawerSpans {
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let mut drawers = DrawerState::new(desktop.motion.clone());
        drawers.open_direct(drawer, Duration::from_secs(0));
        drawers.tick(Duration::from_secs(10));
        drawer::frame_spans(&desktop, screen, &measured_sizes(&panels_model()), &drawers)
            .expect("an open drawer plans")
    }

    #[test]
    fn the_controls_page_sits_at_the_rail_and_grows_past_it() {
        let spans = settled_spans(drawer::Drawer::Controls);
        let (origin, shown) = controls_page_placement(spans.left, 60.0);
        // The page origin at the rail (the box's fixed edge), y at the
        // span's start; the shown box is the eased wall minus the band.
        assert_eq!(origin, (60.0, spans.left.from));
        assert_eq!(shown, (spans.left.depth - 60.0, spans.left.to - spans.left.from));
        // Fully open: exactly the reference BODY wide.
        assert_eq!(shown.0, crate::render::controls::BODY);
    }

    #[test]
    fn the_session_page_rides_the_wall_in_strip_coordinates() {
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let spans = settled_spans(drawer::Drawer::Session);
        let mut logical = FrameGeometry::from_config(&desktop, screen.0, screen.1).expect("plans");
        let mut device = logical.clone();
        apply_drawer_spans(&mut logical, &mut device, &spans, 1);
        let plan = logical.plan();
        let buffer = plan_edge(&plan, Edge::Right).buffer;
        let (origin, shown) =
            session_page_placement(spans.right, (buffer.x, buffer.y), 1920.0, 1);
        // The page origin at the moving inner wall, y at the span's
        // start; the strip buffer's own origin subtracted on both axes.
        assert_eq!(origin, (1920.0 - spans.right.depth - buffer.x as f32, spans.right.from - buffer.y as f32));
        assert_eq!(shown, (spans.right.depth, spans.right.to - spans.right.from));
        // The shown box stays inside the strip's pixmap.
        assert!(origin.0 >= 0.0);
        assert!(origin.0 + shown.0 <= buffer.width as f32);
    }

    #[test]
    fn the_corner_hole_shifts_into_the_top_strip_coordinates() {
        // The corner pinned to the screen's top-right; the top strip's
        // buffer starts at the rail width (60), so the hole's left edge
        // shifts left by exactly that and the depth rides verbatim.
        let hole = notes_hole_strip_local((372.0, 200.0), 60.0, 1920.0);
        assert_eq!(hole.from, 1920.0 - 372.0 - 60.0);
        assert_eq!(hole.to, 1920.0 - 60.0);
        assert_eq!(hole.depth, 200.0);
    }

    // -----------------------------------------------------------------
    // F16 S7: the OSD panel — span bridge, session-only scrim, slots
    // -----------------------------------------------------------------

    #[test]
    fn the_osd_span_bridges_into_both_geometries() {
        let doc = scale_one_config();
        let mut logical = FrameGeometry::from_config(&doc, 1920, 1080).expect("logical");
        let mut device = device_geometry(&doc, (1920, 1080), 2).expect("device");
        let spans = DrawerSpans {
            osd: frame::Span { from: 368.0, to: 712.0, depth: 62.0, radius: 0.0 },
            ..session_spans()
        };
        apply_drawer_spans(&mut logical, &mut device, &spans, 2);
        assert_eq!(logical.osd, spans.osd, "logical lands verbatim");
        assert_eq!(
            device.osd,
            frame::Span { from: 736.0, to: 1424.0, depth: 124.0, radius: 0.0 },
            "device lifted exactly once"
        );
    }

    #[test]
    fn the_scrim_fraction_rides_the_session_depth_alone() {
        let doc = scale_one_config();
        let mut logical = FrameGeometry::from_config(&doc, 1920, 1080).expect("logical");
        let mut device = device_geometry(&doc, (1920, 1080), 1).expect("device");
        // Session at full depth: the scrim follows at 1.
        apply_drawer_spans(&mut logical, &mut device, &session_spans(), 1);
        assert_eq!(logical.scrim, 1.0);
        // Half-eased session depth: half the scrim (the fade).
        let mut half = session_spans();
        half.right.depth = 44.0;
        apply_drawer_spans(&mut logical, &mut device, &half, 1);
        assert!((logical.scrim - 0.5).abs() < 1e-6);
        // An OSD peek (the F16 panel) brings NONE: hover drawers never dim.
        let mut peeked = session_spans();
        peeked.right = frame::Span::CLOSED;
        peeked.osd = frame::Span { from: 368.0, to: 712.0, depth: 62.0, radius: 0.0 };
        apply_drawer_spans(&mut logical, &mut device, &peeked, 1);
        assert_eq!(logical.scrim, 0.0, "the OSD panel never dims");
        // The notification corner neither.
        let mut corner = session_spans();
        corner.right = frame::Span::CLOSED;
        corner.corner = (372.0, 200.0);
        apply_drawer_spans(&mut logical, &mut device, &corner, 1);
        assert_eq!(logical.scrim, 0.0, "the corner never dims");
    }

    #[test]
    fn the_osd_slot_resolves_vertical_fractions_and_steering_clamps() {
        let config = dash_config();
        let layout = controls::layout_controls(&config, &panels_model(), Panel::Osd);
        // A press inside the volume column: the kind + the column fraction.
        assert_eq!(
            osd_slot_in(&layout, 31.0, 91.0),
            Some((SliderKind::Volume, 0.5)),
            "mid-column reads half"
        );
        assert_eq!(osd_slot_in(&layout, 31.0, 20.0).map(|(kind, _)| kind), Some(SliderKind::Volume));
        assert_eq!(osd_slot_in(&layout, 31.0, 240.0).map(|(kind, _)| kind), Some(SliderKind::Brightness));
        // Steering: the column's clamped fraction wherever the pointer
        // strays — the drag never loses its axis.
        assert_eq!(osd_drag_fraction(&layout, SliderKind::Volume, 31.0, 400.0), Some(0.0));
        assert_eq!(osd_drag_fraction(&layout, SliderKind::Volume, 31.0, -50.0), Some(1.0));
        assert_eq!(osd_drag_fraction(&layout, SliderKind::Brightness, 31.0, 400.0), Some(0.0));
        // But a press outside every column routes nothing.
        assert_eq!(osd_slot_in(&layout, 31.0, 400.0), None);
        assert_eq!(osd_slot_in(&layout, 31.0, 5.0), None);
    }

    #[test]
    fn panel_slots_resolve_items_before_sliders_and_clamp_fractions() {
        let config = dash_config();
        let model = panels_model();
        let layout = controls::layout_controls(&config, &model, Panel::Controls);
        // The volume icon's center: a mute hit, even though it rides
        // inside the row's slider band.
        let mute = layout
            .items
            .iter()
            .find(|item| matches!(item.target, ControlTarget::Mute { device: crate::audio::Device::Output }))
            .expect("the live sink draws a mute hit");
        let (cx, cy) = (mute.rect.0 + mute.rect.2 / 2.0, mute.rect.1 + mute.rect.3 / 2.0);
        assert_eq!(
            panel_slot_in(&layout, cx, cy),
            Some(PanelSlot::Item(ControlTarget::Mute { device: crate::audio::Device::Output }))
        );
        // The band beside the icon (over the groove's start): the row
        // slider with the groove fraction under the pointer.
        let slider = layout.sliders.iter().find(|s| s.kind == SliderKind::Volume).expect("volume row");
        let (bx, by) = (slider.groove.0 + slider.groove.2 * 0.25, slider.band.1 + 18.0);
        assert_eq!(
            panel_slot_in(&layout, bx, by),
            Some(PanelSlot::Slider(SliderKind::Volume, 0.25))
        );
        // A point off every row: no slot at all.
        assert_eq!(panel_slot_in(&layout, 5.0, 5.0), None);
    }

    /// One offline rehearsal for an EDGE page: plan the spans, lift the
    /// geometry, paint the strip's paper (kept as the page-less
    /// reference), paint the page over it, and answer strip-local
    /// presses from the returned layout — the full draw path without
    /// Wayland. The reference lets proofs assert "only the shown box
    /// changed" against the strip's own scrim, byte for byte.
    fn rehearse_edge_page(
        drawer: drawer::Drawer,
        panel: Panel,
    ) -> (
        tiny_skia::Pixmap,
        tiny_skia::Pixmap,
        ControlsLayout,
        (f32, f32),
        [u8; 4],
    ) {
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let spans = settled_spans(drawer);
        let mut logical = FrameGeometry::from_config(&desktop, screen.0, screen.1).expect("plans");
        let mut device = logical.clone();
        apply_drawer_spans(&mut logical, &mut device, &spans, 1);
        let plan = logical.plan();
        let device_plan = device.plan();
        let edge = match drawer {
            drawer::Drawer::Controls => Edge::Left,
            drawer::Drawer::Session => Edge::Right,
            _ => unreachable!("edge pages are the controls and session only"),
        };
        let strip = plan_edge(&plan, edge);
        let mut pixmap =
            tiny_skia::Pixmap::new(strip.buffer.width, strip.buffer.height).expect("strip canvas");
        let config = dash_config();
        assert!(frame::paint_strip(
            &mut pixmap,
            &device,
            plan_edge(&device_plan, edge),
            config.theme.bg
        ));
        let reference = pixmap.clone();
        let model = panels_model();
        let (origin, shown) = match edge {
            Edge::Left => controls_page_placement(spans.left, logical.rail),
            _ => {
                let buffer = strip.buffer;
                session_page_placement(spans.right, (buffer.x, buffer.y), screen.0 as f32, 1)
            }
        };
        let page_size = controls::panel_size(&model, panel);
        let mut engine = TextEngine::new();
        let layout = paint_edge_page(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            panel,
            origin,
            shown,
            page_size,
            1.0,
        )
        .expect("the shown page paints and publishes");
        let paper_rgba = config.theme.bg;
        let paper = [paper_rgba.r, paper_rgba.g, paper_rgba.b, paper_rgba.a];
        (pixmap, reference, layout, origin, paper)
    }

    fn pixel(pixmap: &tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 4] {
        let c = pixmap.pixel(x, y).expect("in bounds").demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    }

    #[test]
    fn the_session_page_paints_into_the_right_strip_and_routes_presses() {
        let (pixmap, _reference, layout, origin, paper) =
            rehearse_edge_page(drawer::Drawer::Session, Panel::Session);
        // Every page item lands exactly `origin` off its page position.
        let config = dash_config();
        let page = controls::layout_controls(&config, &panels_model(), Panel::Session);
        for (page_item, strip_item) in page.items.iter().zip(&layout.items) {
            assert_eq!(
                strip_item.rect,
                (page_item.rect.0 + origin.0, page_item.rect.1 + origin.1, page_item.rect.2, page_item.rect.3)
            );
            assert_eq!(strip_item.target, page_item.target);
        }
        // A press at the drawn Log out button's center resolves to it.
        let logout = page
            .items
            .iter()
            .find(|item| matches!(item.target, ControlTarget::Session(crate::render::controls::SessionAction::Logout)))
            .expect("the menu draws Log out");
        let (cx, cy) = (
            logout.rect.0 + logout.rect.2 / 2.0 + origin.0,
            logout.rect.1 + logout.rect.3 / 2.0 + origin.1,
        );
        assert_eq!(
            panel_slot_in(&layout, cx, cy),
            Some(PanelSlot::Item(ControlTarget::Session(
                crate::render::controls::SessionAction::Logout
            )))
        );
        // The page really painted over the paper, and nothing painted
        // past the wall (the strip side beyond the shown box).
        let mut differing = 0u32;
        for dy in 0..logout.rect.3 as u32 {
            for dx in 0..logout.rect.2 as u32 {
                let px = pixel(
                    &pixmap,
                    (logout.rect.0 + origin.0 + dx as f32) as u32,
                    (logout.rect.1 + origin.1 + dy as f32) as u32,
                );
                if px != paper {
                    differing += 1;
                }
            }
        }
        assert!(differing > 50, "the buttons painted over the paper, got {differing}");
    }

    #[test]

    #[test]
    fn the_controls_page_paints_beside_the_bar_and_never_off_its_box() {
        let (pixmap, reference, layout, origin, paper) =
            rehearse_edge_page(drawer::Drawer::Controls, Panel::Controls);
        // The published layout is strip-local: items exactly `origin` off
        // their page positions, sliders along.
        let config = dash_config();
        let model = panels_model();
        let page = controls::layout_controls(&config, &model, Panel::Controls);
        for (page_slider, strip_slider) in page.sliders.iter().zip(&layout.sliders) {
            assert_eq!(
                strip_slider.band,
                (page_slider.band.0 + origin.0, page_slider.band.1 + origin.1, page_slider.band.2, page_slider.band.3)
            );
            assert_eq!(strip_slider.kind, page_slider.kind);
        }
        // A press over the brightness groove resolves its fraction.
        let bright = layout.sliders.iter().find(|s| s.kind == SliderKind::Brightness).expect("brightness row");
        let (bx, by) = (bright.groove.0 + bright.groove.2 * 0.5, bright.band.1 + 18.0);
        assert_eq!(
            panel_slot_in(&layout, bx, by),
            Some(PanelSlot::Slider(SliderKind::Brightness, 0.5))
        );
        // The page painted inside the shown box…
        let volume = layout.sliders.iter().find(|s| s.kind == SliderKind::Volume).expect("volume row");
        let mut differing = 0u32;
        for dy in 0..volume.band.3 as u32 {
            for dx in 0..volume.band.2 as u32 {
                let px = pixel(&pixmap, (volume.band.0 + dx as f32) as u32, (volume.band.1 + dy as f32) as u32);
                if px != paper {
                    differing += 1;
                }
            }
        }
        assert!(differing > 100, "the level rows painted over the paper, got {differing}");
        // …and nothing painted off the box: above the shown extent the
        // strip stays byte-identical to the page-less reference (its own
        // scrim, untouched) — the mask kept every page pixel inside the
        // shown box.
        for dx in 0u32..340 {
            for dy in 0u32..40 {
                let x = origin.0 as u32 + dx;
                let y = (origin.1 - 60.0) as u32 + dy;
                assert_eq!(
                    pixel(&pixmap, x, y),
                    pixel(&reference, x, y),
                    "no page pixels off the box at {x},{y}"
                );
            }
        }
        // Below the box too.
        for dx in 0u32..340 {
            for dy in 0u32..20 {
                let x = origin.0 as u32 + dx;
                let y = (origin.1 + 160.0) as u32 + dy;
                assert_eq!(
                    pixel(&pixmap, x, y),
                    pixel(&reference, x, y),
                    "no page pixels below the box at {x},{y}"
                );
            }
        }
    }

    #[test]
    fn the_dashboard_hole_shifts_into_the_strip_coordinates() {
        // The pinned 1920×1080 box, centered: 589..1389 on screen; the
        // top strip's buffer starts at the rail width (60), so the
        // page's origin shifts left by exactly that. The depth rides
        // verbatim — the strip's y origin is the screen's top row.
        let hole = dashboard::DashHole { from: 589.0, to: 1389.0, depth: 446.0 };
        assert_eq!(
            dashboard_hole_strip_local(hole, 60.0),
            dashboard::DashHole { from: 529.0, to: 1329.0, depth: 446.0 }
        );
    }

    #[test]
    fn the_painted_page_routes_presses_in_strip_coordinates() {
        // The full draw-path rehearsal, offline: planned spans → the
        // strip-local hole → paint into the planned top strip → the
        // returned layout answers strip-local presses.
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let mut drawers = DrawerState::new(desktop.motion.clone());
        drawers.open_direct(drawer::Drawer::Dashboard, Duration::from_secs(0));
        drawers.tick(Duration::from_secs(10));
        let spans = drawer::frame_spans(&desktop, screen, &DrawerSizes::reference(), &drawers)
            .expect("an open drawer plans");
        let hole = dashboard::dashboard_hole(&spans).expect("the open dashboard shows a hole");
        let mut logical = FrameGeometry::from_config(&desktop, screen.0, screen.1).expect("plans");
        let mut device = logical.clone();
        apply_drawer_spans(&mut logical, &mut device, &spans, 1);
        let plan = logical.plan();
        let top = plan_edge(&plan, Edge::Top);
        let local = dashboard_hole_strip_local(hole, top.buffer.x as f32);
        // The shift is exactly the strip buffer's own x origin.
        assert_eq!(local.from, hole.from - top.buffer.x as f32);
        assert_eq!(local.to, hole.to - top.buffer.x as f32);
        assert_eq!(local.depth, hole.depth);
        // The shifted hole stays inside the strip's pixmap.
        assert!(local.from >= 0.0 && local.to <= top.buffer.width as f32);

        let config = dash_config();
        let model = dash_model();
        let page = dashboard::layout_dashboard(&config, &model, DashTab::Dashboard);
        let (w, h) = (top.buffer.width, top.buffer.height);
        let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("top strip canvas");
        let device_plan = device.plan();
        assert!(frame::paint_strip(
            &mut pixmap,
            &device,
            plan_edge(&device_plan, Edge::Top),
            config.theme.bg
        ));
        let mut engine = TextEngine::new();
        let layout = dashboard::paint_dashboard(
            &mut pixmap,
            &mut engine,
            &model,
            &config,
            DashTab::Dashboard,
            local,
            1.0,
        );
        // Every page item lands on the strip exactly `local.from` right
        // of its page position — the coordinate contract the press
        // routing rides — carrying the same target.
        for (page_item, strip_item) in page.items.iter().zip(&layout.items) {
            assert_eq!(
                strip_item.rect,
                (
                    page_item.rect.0 + local.from,
                    page_item.rect.1,
                    page_item.rect.2,
                    page_item.rect.3
                )
            );
            assert_eq!(strip_item.target, page_item.target);
        }
        // A press at the Media tab's drawn rect resolves to that tab.
        let media = page
            .items
            .iter()
            .find(|item| matches!(item.target, DashTarget::Tab(DashTab::Media)))
            .expect("the header draws the Media tab");
        let (x, y) = (
            media.rect.0 + media.rect.2 / 2.0 + local.from,
            media.rect.1 + media.rect.3 / 2.0,
        );
        assert_eq!(
            layout.hit_at(x, y).expect("the drawn tab hits").target,
            media.target
        );
        // And the page really painted: ink over the carved paper.
        let paper = config.theme.bg;
        let mut differing = 0u32;
        'scan: for y in 0..(local.depth.min(top.buffer.height as f32) as u32) {
            for x in (local.from as u32)..(local.to.min(top.buffer.width as f32) as u32) {
                let Some(px) = pixmap.pixel(x, y) else { continue };
                let px = px.demultiply();
                if px.alpha() > 0
                    && (px.red() != paper.r || px.green() != paper.g || px.blue() != paper.b)
                {
                    differing += 1;
                    if differing > 50 {
                        break 'scan;
                    }
                }
            }
        }
        assert!(differing > 50, "the page painted ink over the paper");
    }

    // ---------------------------------------------------------------
    // F15 T8: the bottom launcher page
    // ---------------------------------------------------------------

    /// Four apps shaped like the F12 catalog's output: id keys, names,
    /// generic-name details and theme icon names nothing resolves (the
    /// rail's deterministic test names).
    fn launcher_entries() -> Vec<LauncherEntry> {
        [
            ("firefox", "Firefox", Some("Web browser")),
            ("files", "Files", Some("File manager")),
            ("terminal", "Terminal", None),
            ("settings", "Settings", Some("Preferences")),
        ]
        .into_iter()
        .map(|(key, name, detail)| LauncherEntry {
            key: key.to_string(),
            kind: crate::render::launcher::LauncherRowKind::App,
            name: name.to_string(),
            detail: detail.map(str::to_string),
            icon: "no-theme-carries-this-icon".to_string(),
        })
        .collect()
    }

    /// Rehearses the bottom drawer's launcher page offline: the Ink
    /// preset on a 1920×1080 screen, the launcher opened directly and
    /// settled, the measured boxes fed from the given page snapshot, the
    /// planned spans mapped into the bottom strip's coordinates, the
    /// page painted over the carved paper. Returns the strip pixmap, its
    /// page-less reference, the published layout, the page origin and
    /// the paper color.
    fn rehearse_launcher_page(
        rows: &[LauncherEntry],
        query: &str,
        selected: Option<usize>,
        first_row: usize,
        viewport: usize,
    ) -> (tiny_skia::Pixmap, tiny_skia::Pixmap, LauncherLayout, (f32, f32), [u8; 4]) {
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let mut drawers = DrawerState::new(desktop.motion.clone());
        drawers.open_direct(drawer::Drawer::Launcher, Duration::from_secs(0));
        drawers.tick(Duration::from_secs(10));
        let snapshot = LauncherSnapshot::Apps {
            rows: rows.to_vec(),
            query: query.to_string(),
            selected,
            first_row,
            viewport,
        };
        let sizes = DrawerSizes {
            launcher_width: snapshot.measured().0,
            launcher_height: snapshot.measured().1,
            ..DrawerSizes::reference()
        };
        let spans = drawer::frame_spans(&desktop, screen, &sizes, &drawers)
            .expect("an open drawer plans");
        let mut logical = FrameGeometry::from_config(&desktop, screen.0, screen.1).expect("plans");
        let mut device = logical.clone();
        apply_drawer_spans(&mut logical, &mut device, &spans, 1);
        let plan = logical.plan();
        let device_plan = device.plan();
        let strip = plan_edge(&plan, Edge::Bottom);
        let mut pixmap =
            tiny_skia::Pixmap::new(strip.buffer.width, strip.buffer.height).expect("strip canvas");
        let config = dash_config();
        assert!(frame::paint_strip(
            &mut pixmap,
            &device,
            plan_edge(&device_plan, Edge::Bottom),
            config.theme.bg
        ));
        let reference = pixmap.clone();
        let (origin, shown) = launcher_page_placement(
            spans.bottom,
            (strip.buffer.x, strip.buffer.y),
            screen.1 as f32,
            1,
        );
        let mut engine = TextEngine::new();
        let layout = paint_launcher_page(
            &mut pixmap,
            &mut engine,
            &snapshot.page(),
            &config,
            origin,
            shown,
            spans.bottom_radius,
            1.0,
        )
        .expect("the shown launcher page paints and publishes");
        let paper_rgba = config.theme.bg;
        let paper = [paper_rgba.r, paper_rgba.g, paper_rgba.b, paper_rgba.a];
        (pixmap, reference, layout, origin, paper)
    }

    #[test]
    fn the_launcher_hole_shifts_into_the_bottom_strip_coordinates() {
        // The pinned four-row box (683 wide, 325 deep) centered at x
        // 589..1272 on the 1920×1080 screen; the bottom strip's buffer
        // starts at the rail width (60) and some bot_y above the box, so
        // the page's origin subtracts both — the y origin landing at the
        // box's top wall (screen height − depth) lifted into strip
        // coordinates.
        let span = frame::Span { from: 589.0, to: 1272.0, depth: 325.0, radius: 32.8125 };
        let ((x, y), shown) = launcher_page_placement(span, (60, 1019), 1080.0, 1);
        assert_eq!((x, y), (589.0 - 60.0, 1080.0 - 325.0 - 1019.0));
        assert_eq!(shown, (683.0, 325.0));
        // Scale 2: the buffer origin arrives in device px and divides
        // down — the same logical placement.
        let ((x, y), _) = launcher_page_placement(span, (120, 2038), 1080.0, 2);
        assert_eq!((x, y), (589.0 - 60.0, 1080.0 - 325.0 - 1019.0));
    }

    #[test]
    fn the_launcher_page_paints_into_the_bottom_strip_and_routes_presses() {
        let entries = launcher_entries();
        let (pixmap, reference, layout, origin, paper) =
            rehearse_launcher_page(&entries, "", None, 0, 7);
        // The published layout is strip-local: every row and the field
        // sit exactly `origin` off their page positions, carrying the
        // same targets and absolute row indices.
        let page = launcher::LauncherPage::bare(&entries, 7);
        let page_layout = launcher::layout_launcher(&page);
        for (page_item, strip_item) in page_layout.items.iter().zip(&layout.items) {
            assert_eq!(
                strip_item.rect,
                (
                    page_item.rect.0 + origin.0,
                    page_item.rect.1 + origin.1,
                    page_item.rect.2,
                    page_item.rect.3
                )
            );
            assert_eq!(strip_item.target, page_item.target);
            assert_eq!(strip_item.row, page_item.row);
        }
        assert_eq!(
            layout.field,
            (page_layout.field.0 + origin.0, page_layout.field.1 + origin.1, page_layout.field.2, page_layout.field.3)
        );
        // A press at the second row's center resolves to it; the field's
        // center routes NOTHING (the keyboard already sits on the strip —
        // T4) but stays inside the page's hole (no outside dismissal).
        let second = &layout.items[1];
        assert_eq!(
            launcher_slot_in(&layout, second.rect.0 + 10.0, second.rect.1 + second.rect.3 / 2.0),
            Some(LauncherSlot::App("files".to_string()))
        );
        let (fx, fy) = (layout.field.0 + 40.0, layout.field.1 + layout.field.3 / 2.0);
        assert_eq!(launcher_slot_in(&layout, fx, fy), None, "the field routes nothing");
        assert!(layout.hole_contains(fx, fy), "the field is inside the drawer");
        // Off the shown box — left of it, above it — nothing resolves and
        // the hole does not contain (the click-outside dismissal).
        assert_eq!(launcher_slot_in(&layout, origin.0 - 5.0, origin.1 + 5.0), None);
        assert_eq!(launcher_slot_in(&layout, origin.0 + 5.0, origin.1 - 5.0), None);
        assert!(!layout.hole_contains(origin.0 - 5.0, origin.1 + 5.0));
        assert!(!layout.hole_contains(origin.0 + 5.0, origin.1 - 5.0));
        // The page really painted over the paper: the field pill fills
        // card over its whole box.
        let mut differing = 0u32;
        for dy in 0..layout.field.3 as u32 {
            for dx in 0..layout.field.2 as u32 {
                let px = pixel(
                    &pixmap,
                    (layout.field.0 + dx as f32) as u32,
                    (layout.field.1 + dy as f32) as u32,
                );
                if px != paper {
                    differing += 1;
                }
            }
        }
        assert!(differing > 10_000, "the pill painted over the paper, got {differing}");
        // And nothing painted above the shown box: the strip stays
        // byte-identical to the page-less reference there — the top
        // rounded mask kept every page pixel inside the shown box.
        for dx in 0u32..683 {
            for dy in 0u32..25 {
                let x = origin.0 as u32 + dx;
                let y = (origin.1 - 25.0) as u32 + dy;
                assert_eq!(
                    pixel(&pixmap, x, y),
                    pixel(&reference, x, y),
                    "no page pixels above the box at {x},{y}"
                );
            }
        }
    }

    #[test]
    fn a_configure_before_the_output_update_paints_at_the_surface_size_and_retypes_republish() {
        // L20-2: the launcher surface can configure the new output size
        // before the frame's own output update lands. The page must be laid
        // out from the SURFACE size (bottom-anchored there), never the
        // stale frame one, and typing must republish fresh hit targets.
        let desktop = scale_one_config();
        let surface = (1280u32, 800u32);
        let entries = launcher_entries();
        let mut drawers = DrawerState::new(desktop.motion.clone());
        drawers.open_direct(drawer::Drawer::Launcher, Duration::from_secs(0));
        drawers.tick(Duration::from_secs(10));
        let first = LauncherSnapshot::Apps {
            rows: entries.clone(),
            query: String::new(),
            selected: None,
            first_row: 0,
            viewport: 7,
        };
        let sizes = DrawerSizes {
            launcher_width: first.measured().0,
            launcher_height: first.measured().1,
            ..DrawerSizes::reference()
        };
        let config = dash_config();
        let mut engine = TextEngine::new();
        let mut canvas = tiny_skia::Pixmap::new(surface.0, surface.1).expect("surface canvas");
        let painted = paint_launcher_page_at(
            &mut canvas,
            &mut engine,
            &config,
            &first,
            surface,
            &sizes,
            &drawers,
            1,
        )
        .expect("an open launcher paints at the surface size");
        let LauncherPublished::Apps(first_layout) = &painted else {
            panic!("the app page publishes an app layout");
        };
        // The page bottom rides the SURFACE's bottom edge, not the stale
        // 1080-high frame screen.
        assert!(
            (painted.hole().1 + painted.hole().3 - surface.1 as f32).abs() < 1.0,
            "the page is bottom-anchored on the configured surface, got {:?}",
            painted.hole()
        );
        // Typing changes the page: the next paint republishes fresh hits.
        let typed = LauncherSnapshot::Apps {
            rows: entries[..1].to_vec(),
            query: "f".to_string(),
            selected: Some(0),
            first_row: 0,
            viewport: 7,
        };
        let mut canvas = tiny_skia::Pixmap::new(surface.0, surface.1).expect("surface canvas");
        let repainted = paint_launcher_page_at(
            &mut canvas,
            &mut engine,
            &config,
            &typed,
            surface,
            &sizes,
            &drawers,
            1,
        )
        .expect("the typed page repaints");
        let LauncherPublished::Apps(typed_layout) = &repainted else {
            panic!("the typed app page publishes an app layout");
        };
        assert_eq!(typed_layout.items.len(), 1, "the typed page published its one row");
        assert_ne!(
            typed_layout.items, first_layout.items,
            "typing republished the hit targets"
        );
        // A closed drawer paints nothing: the caller publishes no page and
        // the surface keeps no input.
        let mut closed = DrawerState::new(desktop.motion.clone());
        closed.close_direct(drawer::Drawer::Launcher, Duration::from_secs(0));
        let mut canvas = tiny_skia::Pixmap::new(surface.0, surface.1).expect("surface canvas");
        assert!(
            paint_launcher_page_at(
                &mut canvas,
                &mut engine,
                &config,
                &typed,
                surface,
                &sizes,
                &closed,
                1,
            )
            .is_none(),
            "a closed launcher publishes no page"
        );
    }

    #[test]
    fn the_wallpaper_page_paints_the_field_and_publishes_the_clear_button() {
        // T10 (S12): the carousel page paints the reference SearchBar — the
        // pill, the typed `>wallpaper ` and the clear × — and the published
        // strip-local layout carries the button's press box for the wiring.
        let desktop = scale_one_config();
        let surface = (1280u32, 800u32);
        let mut solid = tiny_skia::Pixmap::new(64, 36).expect("thumb");
        for p in solid.pixels_mut() {
            *p = tiny_skia::PremultipliedColorU8::from_rgba(200, 40, 40, 255).expect("opaque");
        }
        let solid = std::sync::Arc::new(solid);
        let entries: Vec<WallpaperThumb> = (0..5)
            .map(|i| WallpaperThumb {
                path: PathBuf::from(format!("/tmp/oh-f17-test/w{i}.png")),
                name: format!("w{i}.png"),
                thumb: Some(solid.clone()),
            })
            .collect();
        let snapshot = LauncherSnapshot::Wallpaper {
            entries,
            query: ">wallpaper ".to_string(),
            selected: 2,
            width: launcher::carousel_drawer_width(1100.0, 5),
            dir: "~/Pictures/Wallpapers".to_string(),
        };
        let sizes = DrawerSizes {
            launcher_width: snapshot.measured().0,
            launcher_height: snapshot.measured().1,
            ..DrawerSizes::reference()
        };
        let mut drawers = DrawerState::new(desktop.motion.clone());
        drawers.open_direct(drawer::Drawer::Launcher, Duration::from_secs(0));
        drawers.tick(Duration::from_secs(10));
        let config = dash_config();
        let mut engine = TextEngine::new();
        let mut canvas = tiny_skia::Pixmap::new(surface.0, surface.1).expect("surface canvas");
        let painted = paint_launcher_page_at(
            &mut canvas,
            &mut engine,
            &config,
            &snapshot,
            surface,
            &sizes,
            &drawers,
            1,
        )
        .expect("the open carousel paints and publishes");
        let LauncherPublished::Wallpaper(layout) = &painted else {
            panic!("the carousel publishes a carousel layout");
        };
        // The published button sits inside the published field (strip-local).
        let clear = layout.clear.expect("the typed carousel publishes the clear button");
        assert!(clear.0 >= layout.field.0 && clear.0 + clear.2 <= layout.field.0 + layout.field.2 + 0.01);
        // The pill covers the field (transparent canvas: every painted pixel
        // carries alpha).
        let pill = count_alpha_in(layout.field, &canvas);
        assert!(pill > 20_000, "the carousel's field paints its pill, got {pill}");
        // And the × paints inside its press box.
        let strokes = count_alpha_in(clear, &canvas);
        assert!(strokes > 20, "the clear glyph paints, got {strokes}");
    }

    /// Painted (alpha > 0) pixels inside a strip-local rect.
    fn count_alpha_in(rect: (f32, f32, f32, f32), pixmap: &tiny_skia::Pixmap) -> u32 {
        let mut count = 0u32;
        for y in rect.1 as u32..(rect.1 + rect.3).ceil() as u32 {
            for x in rect.0 as u32..(rect.0 + rect.2).ceil() as u32 {
                if pixmap.pixel(x, y).is_some_and(|p| p.alpha() > 0) {
                    count += 1;
                }
            }
        }
        count
    }

    /// T10 review artifact: renders the wallpaper carousel's states to PNG
    /// under `$OH_SHELL_WALLPAPER_RENDER_DIR` (a fresh mktemp dir) for the
    /// transaction controller's eye. Never runs in the suite: `#[ignore]`d
    /// AND env-gated, so plain `cargo test` (even `--ignored`) does nothing
    /// without the directory. The offscreen-pixmap rule: no screenshots,
    /// no windows — pure pixels.
    #[test]
    #[ignore]
    fn dump_wallpaper_carousel_review_renders() {
        let Some(dir) = std::env::var_os("OH_SHELL_WALLPAPER_RENDER_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("the render dir accepts writes");
        let desktop = scale_one_config();
        let surface = (1920u32, 1080u32);
        let mut drawers = DrawerState::new(desktop.motion.clone());
        drawers.open_direct(drawer::Drawer::Launcher, Duration::from_secs(0));
        drawers.tick(Duration::from_secs(10));
        let config = dash_config();
        let mut engine = TextEngine::new();
        let names = ["red-demon-girl.jpg", "room.png", "showdown.jpg", "violet.png", "aurora.jpg"];
        let colors: [[u8; 3]; 5] =
            [[150, 30, 45], [30, 120, 130], [70, 80, 105], [205, 190, 160], [40, 60, 140]];
        let entries: Vec<WallpaperThumb> = names
            .iter()
            .zip(colors)
            .map(|(name, rgb)| {
                let mut pixmap = tiny_skia::Pixmap::new(320, 180).expect("thumb");
                for p in pixmap.pixels_mut() {
                    *p = tiny_skia::PremultipliedColorU8::from_rgba(
                        rgb[0], rgb[1], rgb[2], 255,
                    )
                    .expect("opaque");
                }
                WallpaperThumb {
                    path: PathBuf::from(format!("~/Pictures/Wallpapers/{name}")),
                    name: (*name).to_string(),
                    thumb: Some(std::sync::Arc::new(pixmap)),
                }
            })
            .collect();
        let mut paint = |name: &str, snapshot: &LauncherSnapshot| {
            let sizes = DrawerSizes {
                launcher_width: snapshot.measured().0,
                launcher_height: snapshot.measured().1,
                ..DrawerSizes::reference()
            };
            // The strip's paper behind the page: the drawer's own bg.
            let mut canvas = tiny_skia::Pixmap::new(surface.0, surface.1).expect("surface");
            let bg = config.theme.bg;
            canvas.fill(tiny_skia::Color::from_rgba(
                bg.r as f32 / 255.0,
                bg.g as f32 / 255.0,
                bg.b as f32 / 255.0,
                bg.a as f32 / 255.0,
            )
            .expect("paper"));
            paint_launcher_page_at(
                &mut canvas,
                &mut engine,
                &config,
                snapshot,
                surface,
                &sizes,
                &drawers,
                1,
            )
            .expect("the page paints");
            let path = dir.join(format!("{name}.png"));
            canvas
                .encode_png()
                .map(|bytes| std::fs::write(&path, bytes).expect("png write"))
                .expect("png encode");
            println!("render: {}", path.display());
        };
        let width = launcher::carousel_drawer_width(1788.0, 5);
        paint(
            "1-carousel-selected-mid",
            &LauncherSnapshot::Wallpaper {
                entries: entries.clone(),
                query: ">wallpaper ".to_string(),
                selected: 2,
                width,
                dir: "~/Pictures/Wallpapers".to_string(),
            },
        );
        paint(
            "2-carousel-selected-first",
            &LauncherSnapshot::Wallpaper {
                entries: entries.clone(),
                query: ">wallpaper ".to_string(),
                selected: 0,
                width,
                dir: "~/Pictures/Wallpapers".to_string(),
            },
        );
        paint(
            "3-carousel-filtered",
            &LauncherSnapshot::Wallpaper {
                entries: entries[1..3].to_vec(),
                query: ">wallpaper room".to_string(),
                selected: 0,
                width,
                dir: "~/Pictures/Wallpapers".to_string(),
            },
        );
        paint(
            "4-carousel-empty-dir-hint",
            &LauncherSnapshot::Wallpaper {
                entries: Vec::new(),
                query: ">wallpaper ".to_string(),
                selected: 0,
                width,
                dir: "~/Pictures/Wallpapers".to_string(),
            },
        );
        // The discoverable entry: typing `>` offers the command row.
        paint(
            "5-gt-offers-the-command",
            &LauncherSnapshot::Apps {
                rows: vec![LauncherEntry {
                    key: "wallpaper".to_string(),
                    kind: crate::render::launcher::LauncherRowKind::Action,
                    name: "Wallpaper".to_string(),
                    detail: Some("Pick a wallpaper from your wallpapers folder".to_string()),
                    icon: "wallpaper-symbolic".to_string(),
                }],
                query: ">".to_string(),
                selected: Some(0),
                first_row: 0,
                viewport: 7,
            },
        );
    }

    #[test]
    fn an_empty_launcher_paints_the_no_results_state_and_the_field_only() {
        let entries: Vec<LauncherEntry> = Vec::new();
        let (pixmap, _reference, layout, origin, paper) =
            rehearse_launcher_page(&entries, "zz", None, 0, 7);
        // No rows hit; the field sits inside the box and routes nothing.
        assert!(layout.items.is_empty());
        assert_eq!(
            launcher_slot_in(&layout, layout.field.0 + 10.0, layout.field.1 + 5.0),
            None
        );
        assert!(layout.hole_contains(layout.field.0 + 10.0, layout.field.1 + 5.0));
        // The "No results" state paints over the paper in the rows area
        // (the reference's own two-line empty row).
        let mut differing = 0u32;
        for dy in 0..launcher::ROW as u32 {
            for dx in 0..launcher::ROW_W as u32 {
                let px = pixel(
                    &pixmap,
                    (origin.0 + launcher::PAD + dx as f32) as u32,
                    (origin.1 + launcher::PAD + dy as f32) as u32,
                );
                if px != paper {
                    differing += 1;
                }
            }
        }
        assert!(differing > 30, "the empty state painted, got {differing}");
        // And the drawer itself measured the one-row depth, not the
        // pinned seven rows — the reference's own depth-at-rows rule.
        assert_eq!(launcher::measured_height(0), 150.25);
    }

    #[test]
    fn a_closing_launcher_routes_no_row_press() {
        // Defect 8 of the L8 review: the closing drawer's published page must
        // not receive presses (a row press reopened it).
        let published = LauncherPublished::Apps(LauncherLayout {
            hole: (0.0, 0.0, 683.0, 325.0),
            items: vec![LauncherItem {
                rect: (10.0, 10.0, 100.0, 50.0),
                target: LauncherTarget::App("firefox".to_string()),
                row: 0,
            }],
            field: (0.0, 300.0, 683.0, 47.0),
        });
        let open = launcher_press_slot(true, Some(&published), 20.0, 20.0);
        assert_eq!(open, Some(LauncherSlot::App("firefox".to_string())));
        assert_eq!(launcher_press_slot(false, Some(&published), 20.0, 20.0), None);
        assert_eq!(launcher_press_slot(true, None, 20.0, 20.0), None, "no published page routes nothing");
    }

    #[test]
    fn translating_the_wallpaper_layout_moves_the_clear_button_too() {
        // T10: the published strip-local layout carries the button's press
        // box through the page-to-strip translation; an untyped page carries
        // its absence.
        let layout = WallpaperLayout {
            hole: (0.0, 0.0, 900.0, 300.0),
            items: Vec::new(),
            field: (10.0, 200.0, 880.0, 47.0),
            clear: Some((850.0, 210.0, 26.0, 26.0)),
        };
        let moved = translate_wallpaper_layout(&layout, (60.0, 500.0));
        assert_eq!(moved.clear, Some((910.0, 710.0, 26.0, 26.0)));
        let untyped = WallpaperLayout { clear: None, ..layout };
        assert_eq!(translate_wallpaper_layout(&untyped, (60.0, 500.0)).clear, None);
    }

    #[test]
    fn clear_presses_answer_only_on_the_wallpaper_page() {
        // T10: the carousel's field clear button routes a query clear; the
        // app page's field routes nothing (the keyboard sits on the surface).
        let wallpaper = LauncherPublished::Wallpaper(WallpaperLayout {
            hole: (0.0, 0.0, 900.0, 300.0),
            items: Vec::new(),
            field: (13.6, 200.0, 872.0, 47.75),
            clear: Some((830.0, 210.0, 26.0, 26.0)),
        });
        assert!(wallpaper.clear_at(840.0, 220.0), "on the button is a clear");
        assert!(!wallpaper.clear_at(10.0, 220.0), "off the button is not a clear");
        assert!(!wallpaper.clear_at(840.0, 250.0), "below the button is not a clear");
        let apps = LauncherPublished::Apps(LauncherLayout {
            hole: (0.0, 0.0, 683.0, 325.0),
            items: Vec::new(),
            field: (13.6, 250.0, 655.0, 47.75),
        });
        assert!(!apps.clear_at(400.0, 270.0), "the app page's field routes nothing");
        assert!(!apps.clear_at(600.0, 270.0));
    }

    #[test]
    fn the_catalog_rows_map_into_painter_rows_verbatim() {
        // F16 T4's row mapping (the F15 T8 rule, restated pure): name
        // over generic detail, raw icon, empty generic → name-only row —
        // never an invented detail line.
        let app = crate::launcher_catalog::AppEntry {
            id: "firefox".to_string(),
            name: "Firefox".to_string(),
            icon: "firefox".to_string(),
            desktop_path: std::path::PathBuf::from("/usr/share/applications/firefox.desktop"),
            generic: Some("Web browser".to_string()),
            keywords: Vec::new(),
        };
        let row = launcher_row_of(&app);
        assert_eq!(row.key, "firefox");
        assert_eq!(row.name, "Firefox");
        assert_eq!(row.detail.as_deref(), Some("Web browser"));
        assert_eq!(row.icon, "firefox");
        let bare = launcher_row_of(&crate::launcher_catalog::AppEntry {
            generic: None,
            ..app.clone()
        });
        assert_eq!(bare.detail, None);
        let blank = launcher_row_of(&crate::launcher_catalog::AppEntry {
            generic: Some("   ".to_string()),
            ..app
        });
        // A blank-but-present generic rides along (the F15 rule: only an
        // ABSENT generic draws a name-only row).
        assert_eq!(blank.detail.as_deref(), Some("   "));
    }

    #[test]
    fn a_parked_rail_blinds_its_published_hits_even_with_identical_input_rects() {
        // F15 T4 verifier fix: a scale-only reload whose pool growth
        // failed leaves the logical plan — and so the input rects —
        // untouched and the surface in place, yet parks the strip: its
        // pixels froze while the shell's scale, the plan and the
        // pending input region moved on. The published hits describe
        // pixels the strip can no longer reconcile, so they must not
        // route (fail-closed, exactly like a failed draw).
        let rects = vec![(0, 0, 60, 1080)];
        assert!(
            !rail_hits_hold_after_reload(true, true, &rects, &rects, true),
            "a parked rail must not keep routing its published hits"
        );
        assert!(
            park_blinds_rail(Edge::Left),
            "a growth failure on the rail's own edge is evidence against its hits"
        );
    }

    #[test]
    fn an_unchanged_live_rail_keeps_its_published_hits() {
        // PRESERVE: unchanged geometry (same input rects) on a live,
        // unparked strip — a no-op reload must not churn the layout.
        let rects = vec![(0, 0, 60, 1080)];
        assert!(rail_hits_hold_after_reload(true, true, &rects, &rects, false));
    }

    #[test]
    fn reload_hits_blind_only_on_real_rail_evidence() {
        // TRIANGULATE: the pre-existing failure conditions still blind…
        let before = vec![(0, 0, 60, 1080)];
        let moved = vec![(0, 0, 80, 1080)];
        assert!(!rail_hits_hold_after_reload(false, true, &before, &before, false), "retired rail");
        assert!(!rail_hits_hold_after_reload(true, false, &before, &before, false), "recreated rail");
        assert!(!rail_hits_hold_after_reload(true, true, &before, &moved, false), "moved rail rects");
        assert!(!rail_hits_hold_after_reload(true, true, &before, &moved, true), "moved and parked");
        // …and another edge's parked strip never blinds the rail's hits.
        assert!(!park_blinds_rail(Edge::Top));
        assert!(!park_blinds_rail(Edge::Right));
        assert!(!park_blinds_rail(Edge::Bottom));
    }

    #[test]
    fn input_rects_become_surface_local() {
        let plan = preset_plan();
        // The rail's buffer sits at the screen origin: its rects pass
        // through unchanged.
        let rail = surface_local_inputs(plan_edge(&plan, Edge::Left));
        assert!(
            rail.iter().any(|&(x, y, w, h)| x == 0 && y == 0 && w > 0 && h > 0),
            "the rail keeps a rect at the surface origin: {rail:?}"
        );
        // Every other strip's buffer origin shifts its rects: the first
        // paper band of the top strip starts at the surface origin.
        for edge in [Edge::Top, Edge::Right, Edge::Bottom] {
            let strip = plan_edge(&plan, edge);
            if strip.buffer.width == 0 || strip.buffer.height == 0 {
                continue;
            }
            let local = surface_local_inputs(strip);
            assert!(!local.is_empty(), "{edge:?}: paper rects survive");
            for &(x, y, w, h) in &local {
                assert!(x >= 0 && y >= 0, "{edge:?}: rects stay inside: ({x},{y})");
                assert!(
                    x + w <= strip.buffer.width as i32 && y + h <= strip.buffer.height as i32,
                    "{edge:?}: surface-local rect exceeds the buffer: ({x},{y},{w},{h})"
                );
            }
            let (ox, oy) = (strip.buffer.x, strip.buffer.y);
            let first = strip.input.first().copied();
            let expected =
                first.map(|r| (r.x - ox, r.y - oy, r.width as i32, r.height as i32));
            assert_eq!(local.first().copied(), expected, "{edge:?}: origin subtracted");
        }
    }

    #[test]
    fn scaling_lifts_the_plan_into_device_pixels_once() {
        let plan = preset_plan();
        let device = scale_plan(&plan, 2);
        let left = plan_edge(&plan, Edge::Left);
        let device_left = plan_edge(&device, Edge::Left);
        assert_eq!(device_left.buffer.x, left.buffer.x * 2);
        assert_eq!(device_left.buffer.y, left.buffer.y * 2);
        assert_eq!(device_left.buffer.width, left.buffer.width * 2);
        assert_eq!(device_left.buffer.height, left.buffer.height * 2);
        let (lx, ly, lw, lh) = surface_local_inputs(device_left)[0];
        let (sx, sy, sw, sh) = surface_local_inputs(left)[0];
        assert_eq!((lx, ly, lw, lh), (sx * 2, sy * 2, sw * 2, sh * 2));
    }

    #[test]
    fn scale_rect_multiplies_every_component() {
        let rect = PixelRect { x: 73, y: 19, width: 1847, height: 19 };
        assert_eq!(scale_rect(rect, 1), rect);
        assert_eq!(
            scale_rect(rect, 2),
            PixelRect { x: 146, y: 38, width: 3694, height: 38 }
        );
    }

    #[test]
    fn scaled_config_multiplies_only_pixel_thicknesses() {
        let config = scale_one_config();
        let device = scaled_config(&config, 2);
        assert_eq!(device.rail.width, config.rail.width * 2);
        assert_eq!(device.frame.border, config.frame.border * 2);
        assert_eq!(device.frame.screen_radius, config.frame.screen_radius * 2);
        assert_eq!(device.frame.drawer_radius, config.frame.drawer_radius * 2);
        assert_eq!(device.rail.groups, config.rail.groups, "layout knobs untouched");
        assert_eq!(device.fonts, config.fonts, "fonts untouched");
        assert_eq!(device.motion, config.motion, "motion untouched");
    }

    #[test]
    fn paint_strip_follows_the_paper_token() {
        // S20 audit: the frame's paper comes from the config's bg token at
        // PAINT time — no cached pixmap keyed without colour may survive a
        // theme change. Two papers on the same strip geometry must give
        // different pixels (the repaint-from-tokens contract).
        let config = scale_one_config();
        let device = device_geometry(&config, (1920, 1080), 2).expect("device geometry");
        let device_plan = scale_plan(&preset_plan(), 2);
        let strip = plan_edge(&device_plan, Edge::Left);
        let paint_with = |paper: crate::theme::Rgba| {
            let mut pixmap =
                tiny_skia::Pixmap::new(strip.buffer.width, strip.buffer.height).expect("strip");
            assert!(crate::desktop::frame::paint_strip(&mut pixmap, &device, strip, paper));
            let center = (strip.buffer.width / 2, strip.buffer.height / 2);
            pixmap.pixel(center.0, center.1).map(|p| p.demultiply()).expect("center pixel")
        };
        let ink = paint_with(crate::theme::Rgba::rgb(0x1a, 0x1b, 0x26));
        let paper = paint_with(crate::theme::Rgba::rgb(0xff, 0xdb, 0xce));
        let channels = [(ink.red(), paper.red()), (ink.green(), paper.green()), (ink.blue(), paper.blue())];
        let differing = channels.iter().filter(|(a, b)| a != b).count();
        assert_eq!(differing, 3, "every channel follows the paper token");
    }

    #[test]
    fn device_geometry_paints_at_the_screen_times_scale() {
        let config = scale_one_config();
        let device = device_geometry(&config, (1920, 1080), 2).expect("device geometry");
        assert_eq!(device.width, 3840.0);
        assert_eq!(device.height, 2160.0);
        assert_eq!(device.rail, 120.0, "rail thickness in device px");
        assert_eq!(device.border, 12.0, "frame border in device px");
        // The device plan's buffers are device pixels too, and paint_strip
        // takes them directly: pixmap dims == strip.buffer dims.
        let device_plan = scale_plan(&preset_plan(), 2);
        let strip = plan_edge(&device_plan, Edge::Left);
        let mut pixmap = tiny_skia::Pixmap::new(strip.buffer.width, strip.buffer.height)
            .expect("strip pixmap");
        assert!(
            crate::desktop::frame::paint_strip(
                &mut pixmap,
                &device,
                strip,
                crate::theme::Rgba::rgb(0xfc, 0xf5, 0xf3),
            ),
            "paint_strip accepts the scaled plan against the device geometry"
        );
    }

    #[test]
    fn pools_hold_two_idle_strip_buffers_not_a_full_screen() {
        let plan = preset_plan();
        let mut total = 0usize;
        for edge in EDGES {
            let strip = plan_edge(&plan, edge);
            let bytes = strip_pool_bytes(strip.buffer);
            assert_eq!(
                bytes,
                strip.buffer.width as usize
                    * strip.buffer.height as usize
                    * 4
                    * POOL_SLOTS,
                "{edge:?}: exactly two device buffers"
            );
            total += bytes;
            let full = strip_pool_bytes(PixelRect { x: 0, y: 0, width: 1920, height: 1080 });
            assert!(bytes < full, "{edge:?}: never a full-screen pool");
        }
        let fullscreen = 1920 * 1080 * 4 * POOL_SLOTS;
        assert!(
            total * 5 < fullscreen,
            "idle strips stay under a fifth of one full-screen canvas: {total} vs {fullscreen}"
        );
    }

    #[test]
    fn empty_strips_get_no_surface() {
        // A screen narrower than the rail degenerates: the plan clamps to
        // empty buffers and the frame must not map them.
        let doc = crate::desktop::profile::document().expect("the Ink preset parses");
        let geometry = FrameGeometry::from_config(&doc.desktop, 24, 24).expect("geometry clamps");
        let plan = geometry.plan();
        let wanted = wanted_strips(&plan);
        let empty = |r: &PixelRect| r.width == 0 || r.height == 0;
        for edge in EDGES {
            let strip = plan_edge(&plan, edge);
            assert_eq!(
                wanted.contains(&edge),
                !empty(&strip.buffer),
                "{edge:?}: wanted iff its buffer is non-empty"
            );
        }
        // The preset on a real screen maps all four.
        assert_eq!(wanted_strips(&preset_plan()).len(), 4);
    }

    #[test]
    fn a_configure_reveals_the_true_screen_size() {
        // Created before the output reported its mode: the shell guesses
        // 1920×1080, a fill strip's configure tells the truth.
        let guessed = (1920u32, 1080u32);
        // Frame strip: both axes fill; margins in protocol order
        // (top, right, bottom, left).
        let strip_fill = (true, true);
        let strip_margins = (19i32, 73i32, 19i32, 73i32);
        let bound = Some((2560u32, 2560u32));
        let adopted = adopt_configure_size(guessed, strip_fill, strip_margins, (1847, 2160), bound)
            .expect("both axes adopt");
        assert_eq!(adopted, (1993, 2198), "echo plus its margins is the screen extent");
        // The rail: only its height is a fill axis — its explicit width
        // echo (a client-chosen size, also echoed on resolution changes)
        // must never fold into the screen.
        let rail = adopt_configure_size(guessed, (false, true), (0, 1847, 0, 0), (73, 2160), bound)
            .expect("the rail's height adopts");
        assert_eq!(rail, (1920, 2160), "width unchanged, height folded in");
        // Nothing new: no adoption — the echo consistent with the current
        // margins (width 1920 − 73 − 73, height 1080 − 19 − 19) is a fixpoint.
        assert_eq!(
            adopt_configure_size(guessed, strip_fill, strip_margins, (1774, 1042), bound),
            None
        );
        // A zero dimension reports nothing for its axis — the other one
        // still adopts.
        assert_eq!(
            adopt_configure_size(guessed, strip_fill, strip_margins, (0, 1080), bound),
            Some((1920, 1118))
        );
    }

    #[test]
    fn a_mismatched_configure_cannot_ratchet_the_screen() {
        // The F15 reproduction: a stale/mismatched echo folded into the
        // screen on every configure, re-planning ever-wider buffers (niri
        // logged width=17954 on a 1280×800 output). The adoption must be
        // clamped to the real output dimensions and idempotent.
        let real = Some((1280u32, 800u32));
        let fill = (true, true);
        let margins = (0i32, 0i32, 0i32, 73i32);
        // A runaway echo clamps to the real output — and, equal to the
        // current screen, adopts nothing: the loop terminates.
        assert_eq!(adopt_configure_size((1280, 800), fill, margins, (17954, 800), real), None);
        // Without a known output size nothing is adopted at all.
        assert_eq!(adopt_configure_size((1280, 800), fill, margins, (17954, 800), None), None);
        // A legitimate mode change still adopts, within the bound.
        assert_eq!(
            adopt_configure_size((1920, 1080), fill, margins, (1207, 800), real),
            Some((1280, 800))
        );
        // Idempotent: the correct echo for the current plan changes nothing.
        assert_eq!(adopt_configure_size((1280, 800), fill, margins, (1207, 800), real), None);
        // A fixed-axis echo (the rail's width) never moves the screen, no
        // matter how large — the width is not ours to read.
        assert_eq!(
            adopt_configure_size((1280, 800), (false, true), (0, 1207, 0, 0), (9999, 800), real),
            None
        );
    }

    #[test]
    fn the_geometry_latch_holds_the_widest_union_until_settle() {
        // S27: one animation episode's union never shrinks. A closing
        // leg unions shown with a settled target of zero — union(shown,
        // closed) = shown — which used to shrink the strips' buffers per
        // tick (a resize + pool swap each), and toast-row morphs
        // re-target per expiry with the same effect. The latch holds the
        // widest box the episode painted; the caller drops it on settle.
        use crate::desktop::frame::Span;
        let base = DrawerSpans {
            top: Span { from: 0.0, to: 800.0, depth: 250.0, radius: 25.0 },
            corner: (0.0, 0.0),
            right: frame::Span::CLOSED,
            bottom: frame::Span::CLOSED,
            bottom_radius: 0.0,
            left: frame::Span::CLOSED,
            osd: frame::Span::CLOSED,
            popout: frame::Span::CLOSED,
        };
        let target = DrawerSpans {
            top: Span { from: 0.0, to: 800.0, depth: 300.0, radius: 25.0 },
            ..base.clone()
        };
        // Arm: the union rides shown + target, the latch takes it.
        let (latch, union) = DesktopFrame::latched_union_pure(None, &base, Some(&target));
        assert_eq!(union.top.depth, 300.0);
        assert!(latch.is_some());
        // Mid-flight: a shallower shown must NOT shrink the geometry.
        let mut mid = base.clone();
        mid.top.depth = 180.0;
        let (latch, union) = DesktopFrame::latched_union_pure(latch, &mid, Some(&target));
        assert_eq!(union.top.depth, 300.0, "the union holds at its widest");
        // Closing: the settled target collapses; the latch still holds.
        let mut closed_target = target.clone();
        closed_target.top = frame::Span::CLOSED;
        let (latch, union) =
            DesktopFrame::latched_union_pure(latch, &mid, Some(&closed_target));
        assert_eq!(union.top.depth, 300.0, "a closing leg does not shrink per tick");
        assert!(latch.is_some());
        // Settle: the caller drops the latch (animating false) and the
        // exact shown spans ride.
        let (_, union) = DesktopFrame::latched_union_pure(None, &mid, None);
        assert_eq!(union.top.depth, 180.0);
    }

    #[test]
    fn a_drawer_squeezed_echo_cannot_shrink_the_screen() {
        // The S27 sway flap, pinned: while the launcher drawer is open its
        // exclusive zone squeezes the bottom frame band, whose fill echo
        // (height 19 + margin 879) used to fold into "screen height 898";
        // the next strip's echo restored 1080 and the whole frame plan
        // flapped two geometries for the rest of the session, repainting
        // every strip ~80×/s (88 Mpx/s of damage measured). A fill echo
        // whose candidate is neither the authoritative output size nor a
        // bigger truth than the current screen is our own drawer geometry.
        let screen = (1920u32, 1080u32);
        let real = Some((1920u32, 1080u32));
        // The launcher-open bottom band: both axes fill, top margin 879.
        assert_eq!(
            adopt_configure_size(screen, (true, true), (879, 0, 0, 73), (1847, 19), real),
            None,
            "the squeezed echo is drawer geometry, not screen evidence"
        );
        // The same echo with a STALE bound (wl_output has not caught up
        // yet) still refuses: 898 < the screen and confirms nothing.
        assert_eq!(
            adopt_configure_size(screen, (true, true), (879, 0, 0, 73), (1847, 19), Some((1920, 2560))),
            None
        );
        // A reveal still adopts: a bigger truth than the current guess.
        assert_eq!(
            adopt_configure_size(screen, (true, true), (879, 0, 0, 73), (1847, 3199), Some((3840, 4096))),
            Some((1920, 4078)),
            "height 3199 + 879 reveals the real 4078"
        );
        // A confirming echo (matches the bound exactly) is a fixpoint:
        // the adoption would equal the current screen, so nothing moves.
        assert_eq!(
            adopt_configure_size((1920, 1080), (true, true), (0, 0, 0, 73), (1847, 1080), Some((1920, 1080))),
            None,
        );
    }

    #[test]
    fn frame_events_reconcile_in_both_orders() {
        let guess = (1920u32, 1080u32);
        let real = Some((1280u32, 800u32));
        // Order 1 (mode lands after association): the enter adopts with no
        // size known yet; the later update reloads the frame.
        let plan = frame_event_plan(FrameEvent::Enter, false, guess, None);
        assert!(plan.adopt, "identity is the enter's");
        assert_eq!(plan.reload, None, "mode unknown at enter");
        let plan = frame_event_plan(FrameEvent::OutputUpdate, true, guess, real);
        assert!(!plan.adopt, "updates never adopt");
        assert_eq!(plan.reload, Some((1280, 800)), "the true size reloads");

        // Order 2 (inverse reproduction): update_output delivers the true
        // size BEFORE the frame is associated. A nameless frame's surfaces
        // may enter any output, so the update cannot attribute it — and
        // must not adopt. The enter then adopts AND reconciles in the same
        // breath: no reliance on a later event.
        let plan = frame_event_plan(FrameEvent::OutputUpdate, false, guess, real);
        assert_eq!(plan, FrameEventPlan { adopt: false, reload: None });
        let plan = frame_event_plan(FrameEvent::Enter, false, guess, real);
        assert!(plan.adopt, "identity association");
        assert_eq!(plan.reload, Some((1280, 800)), "the known size reloads on association");

        // Steady state: an unchanged or unknown report reloads nothing,
        // whatever the batch frequency.
        assert_eq!(frame_event_plan(FrameEvent::OutputUpdate, true, (1280, 800), real).reload, None);
        assert_eq!(frame_event_plan(FrameEvent::OutputUpdate, true, (1280, 800), None).reload, None);
    }

    #[test]
    fn resolved_screen_falls_back_to_the_mode_when_logical_size_is_absent() {
        use wayland_client::protocol::wl_output::Transform;
        // R3-1 regression: zxdg_output's logical size is often absent
        // entirely; the current wl_output mode (device px) adjusted for
        // scale and transform is the reliable screen.
        assert_eq!(resolved_screen(None, Some((1280, 800)), 1, Transform::Normal), Some((1280, 800)));
        assert_eq!(resolved_screen(None, Some((1280, 800)), 2, Transform::Normal), Some((640, 400)));
        assert_eq!(resolved_screen(None, Some((1280, 800)), 1, Transform::_90), Some((800, 1280)));
        assert_eq!(resolved_screen(None, Some((1280, 800)), 1, Transform::Flipped270), Some((800, 1280)));
        // The reported logical size wins when present; nothing known: none.
        assert_eq!(
            resolved_screen(Some((1920, 1080)), Some((1280, 800)), 1, Transform::Normal),
            Some((1920, 1080))
        );
        assert_eq!(resolved_screen(None, None, 1, Transform::Normal), None);
    }

    #[test]
    fn pool_growth_is_transactional_failure_parks_until_a_safe_replan() {
        use std::cell::Cell;
        use std::io;
        // Failure: the fresh pool cannot be constructed — nothing is
        // committed, the outcome is Failed.
        let committed = Cell::new(false);
        let outcome = transactional_growth(
            100,
            200,
            |target| {
                let _ = target;
                Err::<usize, _>(io::Error::other("fd exhausted"))
            },
            |_| committed.set(true),
        );
        assert_eq!(outcome, GrowthOutcome::Failed);
        assert!(!committed.get(), "a failed growth must not touch the pool");
        // The caller parks: the latch holds through later global changes.
        let mut life = StripLifecycle::new();
        life.on_request();
        life.on_configure();
        life.drawn();
        life.mark_dirty();
        assert!(life.ready());
        life.on_allocation_failure();
        life.mark_dirty();
        assert!(!life.ready(), "parked: no redraw until a safe replan");
        // Recovery: a succeeding growth swaps the fresh pool in and the
        // caller's reset revives exactly once.
        let swapped = Cell::new(0);
        let outcome = transactional_growth(
            100,
            200,
            |target| Ok::<usize, io::Error>(target),
            |pool| swapped.set(pool),
        );
        assert_eq!(outcome, GrowthOutcome::Grew);
        assert_eq!(swapped.get(), 200);
        life.reset_for_replan();
        assert!(life.ready());
        // No growth required: the pool is untouched (no construction).
        let constructed = Cell::new(false);
        let outcome = transactional_growth(
            200,
            200,
            |_: usize| {
                constructed.set(true);
                Ok::<usize, io::Error>(200)
            },
            |_: usize| unreachable!(),
        );
        assert_eq!(outcome, GrowthOutcome::NoGrowth);
        assert!(!constructed.get());
    }

    #[test]
    fn an_allocation_failure_stops_the_dirty_retry_loop() {
        // R4: a failed allocation must not leave the strip dirty — the
        // sweep would retry forever. Parked until a re-plan revives it.
        let mut life = StripLifecycle::new();
        life.on_request();
        life.on_configure();
        life.drawn();
        life.mark_dirty();
        assert!(life.ready(), "the failing draw is about to run");
        life.on_allocation_failure();
        assert!(!life.ready(), "parked after the failure");
        life.mark_dirty();
        assert!(!life.ready(), "global changes do not revive a failed strip");
        life.reset_for_replan();
        assert!(life.ready(), "new capacity: one redraw");
        life.drawn();
        assert!(!life.ready());
    }

    // -- T10: buffers under demand + single-copy clock redraws ----------

    fn rail_layout_fixture() -> RailLayout {
        RailLayout {
            width: 73.0,
            height: 1080.0,
            items: vec![
                RailItem {
                    rect: (12.0, 20.0, 48.0, 90.0),
                    group: 0,
                    module: "clock".into(),
                    target: rail::RailTarget::Clock,
                },
                RailItem {
                    rect: (12.0, 120.0, 48.0, 24.0),
                    group: 1,
                    module: "workspaces".into(),
                    target: rail::RailTarget::Workspace { index: 0 },
                },
            ],
        }
    }

    #[test]
    fn pool_resize_decides_grow_shrink_or_nothing() {
        // The pool rides the CURRENT plan: never grows below the need,
        // never swaps (or parks) on a same-size replan, and follows the
        // plan back DOWN when a drawer closes (buffers under demand).
        assert_eq!(pool_resize(100, 200), PoolResize::Grow { bytes: 200 });
        assert_eq!(
            pool_resize(200, 200),
            PoolResize::SameSize,
            "same size: no swap, no park"
        );
        assert_eq!(pool_resize(200, 100), PoolResize::Shrink { bytes: 100 });
        assert_eq!(pool_resize(0, 0), PoolResize::SameSize);
    }

    #[test]
    fn pool_bytes_follow_the_plan_across_a_drawer_cycle() {
        // T10: the pool decision follows the replan's byte deltas — an
        // open drawer grows its edge's need, a closed drawer shrinks
        // back to the exact idle bytes, idle stays idle-size.
        let idle_geometry = preset_geometry();
        let idle = idle_geometry.plan();
        let mut open_geometry = idle_geometry.clone();
        let mut open_device = idle_geometry.clone();
        apply_drawer_spans(&mut open_geometry, &mut open_device, &session_spans(), 1);
        let open = open_geometry.plan();
        // The right edge's need grows with the drawer and shrinks back.
        let idle_bytes = strip_pool_bytes(scale_rect(plan_edge(&idle, Edge::Right).buffer, 1));
        let open_bytes = strip_pool_bytes(scale_rect(plan_edge(&open, Edge::Right).buffer, 1));
        assert!(open_bytes > idle_bytes, "an open drawer grows its edge's pool need");
        // Idle pools are already idle-size: no swap at all (no park).
        assert_eq!(pool_resize(idle_bytes, idle_bytes), PoolResize::SameSize);
        // Opening: grow to exactly the open plan's bytes.
        assert_eq!(
            pool_resize(idle_bytes, open_bytes),
            PoolResize::Grow { bytes: open_bytes }
        );
        // Closing: shrink back to exactly the idle bytes.
        assert_eq!(
            pool_resize(open_bytes, idle_bytes),
            PoolResize::Shrink { bytes: idle_bytes }
        );
        // Every idle strip stays at its own plan size.
        for edge in EDGES {
            let bytes = strip_pool_bytes(scale_rect(plan_edge(&idle, edge).buffer, 1));
            assert_eq!(
                pool_resize(bytes, bytes),
                PoolResize::SameSize,
                "{edge:?}: idle stays idle-size"
            );
        }
    }

    #[test]
    fn a_failed_shrink_keeps_the_oversized_pool_and_never_parks() {
        // The shrink counterpart of transactional_growth: the fresh pool
        // is committed ONLY on success; a failure keeps the oversized
        // pool — it still satisfies the plan, so the strip stays
        // drawable (a park is reserved for growth failures, as today).
        use std::cell::Cell;
        use std::io;
        let committed = Cell::new(false);
        let outcome = transactional_shrink(
            100,
            |target| {
                let _ = target;
                Err::<usize, _>(io::Error::other("fd exhausted"))
            },
            |_| committed.set(true),
        );
        assert!(outcome.is_err(), "the failure surfaces");
        assert!(!committed.get(), "a failed shrink must not touch the pool");
        // And no park: the oversized pool can still serve draws — only
        // the failure latch parks, and a shrink never sets it.
        let mut life = StripLifecycle::new();
        life.on_request();
        life.on_configure();
        life.drawn();
        life.mark_dirty();
        assert!(
            life.ready(),
            "an oversized pool keeps drawing through a shrink failure"
        );
        // Success swaps the fresh pool in.
        let swapped = Cell::new(0);
        transactional_shrink(100, |target| Ok::<usize, io::Error>(target), |pool| {
            swapped.set(pool)
        })
        .expect("the swap succeeds");
        assert_eq!(swapped.get(), 100);
    }

    #[test]
    fn a_clock_mark_dirties_only_the_rail_lifecycle() {
        // T10: the 10s tick's narrow mark — the left edge owes a
        // clock-only redraw; the other three strips are byte-untouched
        // (no dirty flag, ready stays false), so the tick never
        // repaints the frame strips.
        let mut lifecycle = [StripLifecycle::new(); 4];
        // Every strip settled: configured, drawn, nothing owed.
        for life in &mut lifecycle {
            life.on_request();
            life.on_configure();
            life.drawn();
        }
        assert!(!lifecycle[0].ready());
        mark_clock_strip_lifecycles(&mut lifecycle);
        // Left: owed, and narrowed to the clock box.
        assert!(lifecycle[0].ready(), "the rail redraws");
        assert!(
            lifecycle[0].clock_only_draw(),
            "the redraw may damage only the clock"
        );
        // The others: untouched — no dirty flag, no narrow claim.
        for index in [1, 2, 3] {
            assert!(!lifecycle[index].ready(), "strip {index} does not redraw");
            assert!(!lifecycle[index].clock_only_draw());
        }
        // A coarser mark absorbs the narrow claim (never under-damage).
        lifecycle[0].mark_dirty();
        assert!(!lifecycle[0].clock_only_draw(), "a global mark redraws in full");
        assert!(lifecycle[0].ready());
        // The drawn redraw consumes the narrow claim.
        lifecycle[0].drawn();
        assert!(!lifecycle[0].ready());
        assert!(!lifecycle[0].clock_only_draw());
        // A second tick while the narrow mark is pending stays narrow.
        let mut pending = [StripLifecycle::new(); 4];
        for life in &mut pending {
            life.on_request();
            life.on_configure();
            life.drawn();
        }
        mark_clock_strip_lifecycles(&mut pending);
        mark_clock_strip_lifecycles(&mut pending);
        assert!(pending[0].clock_only_draw(), "consecutive ticks stay narrow");
        // But any other strip's mark never leaks onto the rail's claim.
        pending[1].mark_dirty();
        assert!(pending[0].clock_only_draw(), "another strip's mark is unrelated");
        assert!(pending[1].ready());
    }

    #[test]
    fn clock_damage_lands_on_the_painted_clock_box_in_device_pixels() {
        // The left strip's device buffer at scale 2: 73 logical × 2 wide.
        let buffer = PixelRect { x: 0, y: 0, width: 146, height: 2160 };
        let rects = clock_damage_rects(Some(&rail_layout_fixture()), 2, buffer)
            .expect("a clock item narrows the damage");
        assert_eq!(rects.len(), 1, "one clock item, one rect");
        // Logical (12, 20, 48, 90) + a 12px margin, scale 2, rounded
        // outward: x0=(12−12)·2=0, y0=(20−12)·2=16, x1=(60+12)·2=144,
        // y1=(110+12)·2=244.
        assert_eq!(rects[0], (0, 16, 144, 228));
    }

    #[test]
    fn clock_damage_without_a_confident_clock_box_falls_back_to_full_damage() {
        let buffer = PixelRect { x: 0, y: 0, width: 73, height: 1080 };
        // No layout at all: no confident clock box.
        assert_eq!(clock_damage_rects(None, 1, buffer), None);
        // A layout without a clock item: the same fallback (the
        // workspace item is not clock evidence).
        let mut others = rail_layout_fixture();
        others.items.retain(|item| !matches!(item.target, rail::RailTarget::Clock));
        assert_eq!(clock_damage_rects(Some(&others), 1, buffer), None);
        // A clock that straddles the buffer edge clamps to it — never a
        // negative origin, never an out-of-buffer extent.
        let mut partial = rail_layout_fixture();
        partial.items[0].rect = (-30.0, 1050.0, 48.0, 90.0);
        let rects = clock_damage_rects(Some(&partial), 1, buffer).expect("clamped");
        assert_eq!(
            rects[0],
            (0, 1038, 30, 42),
            "clamped to the buffer bounds"
        );
        // A clock entirely outside the buffer: no confident box — the
        // full-strip fallback (over-damage, never stale pixels).
        let mut outside = rail_layout_fixture();
        outside.items[0].rect = (-30.0, 2000.0, 48.0, 90.0);
        assert_eq!(clock_damage_rects(Some(&outside), 1, buffer), None);
    }

    #[test]
    fn a_late_logical_size_reconciles_the_guessed_screen_once() {
        // Created before the mode landed (the 1920×1080 fallback), then
        // wl_output reports 1280×800: reconcile exactly once.
        assert_eq!(
            reconciled_screen((1920, 1080), Some((1280, 800))),
            Some((1280, 800)),
            "delayed mode adopts"
        );
        // Unchanged report: no churn — update_output fires on every batch.
        assert_eq!(reconciled_screen((1280, 800), Some((1280, 800))), None);
        // Mode still unknown: keep the plan.
        assert_eq!(reconciled_screen((1920, 1080), None), None);
        // A degenerate report clamps instead of collapsing the frame.
        assert_eq!(reconciled_screen((1280, 800), Some((0, 800))), Some((1, 800)));
    }

    #[test]
    fn replan_recomputes_the_whole_frame_or_turns_it_off() {
        let config = scale_one_config();
        let (logical, device, plan, device_plan, zones) =
            replan(&config, (1920, 1080), 2).expect("an enabled profile replans");
        assert_eq!((logical.width, logical.height), (1920.0, 1080.0));
        assert_eq!((device.width, device.height), (3840.0, 2160.0));
        assert_eq!(zones, exclusive_zones(logical.reservations()));
        // The device plan is the logical plan scaled once.
        for edge in EDGES {
            assert_eq!(
                plan_edge(&device_plan, edge).buffer,
                scale_rect(plan_edge(&plan, edge).buffer, 2)
            );
        }
        // A disabled profile replans to nothing: the caller unmaps.
        let mut off = config.clone();
        off.enabled = false;
        assert!(replan(&off, (1920, 1080), 1).is_none());
    }

    #[test]
    fn a_strip_draws_only_after_its_configure_lands() {
        let mut life = StripLifecycle::new();
        assert!(!life.ready(), "unmapped strips never draw");
        life.on_request();
        assert!(!life.ready(), "a committed strip waits for its configure");
        life.on_configure();
        assert!(life.ready(), "the acked configure opens the draw gate");
        life.drawn();
        assert!(!life.ready(), "drawn: nothing owed");
        // The surface stays mapped; the next global change redraws at once.
        life.mark_dirty();
        assert!(life.ready(), "mapped strips redraw without a new roundtrip");
    }

    #[test]
    fn a_moved_rail_invalidates_published_hits_across_a_replan() {
        // The evidence sequence both replan paths must run — capture the
        // left strip's input rects from the OLD plan (swap_plan does it
        // before the assignment), swap, run the strip loop, then verdict
        // against the NEW plan: a rail whose input rects moved must blind
        // the published layout, while an unchanged rail holds (no churn).
        let old = preset_geometry().plan();
        let before = surface_local_inputs(&old.left);
        let mut moved = preset_geometry();
        moved.left = frame::Span { from: 380.0, to: 620.0, depth: 200.0, radius: 0.0 };
        let inputs_after = surface_local_inputs(&moved.plan().left);
        assert_ne!(before, inputs_after, "the replan moved the rail's input rects");
        assert!(
            !rail_hits_hold_after_reload(true, true, &before, &inputs_after, false),
            "moved rail inputs must blind the published hits across the replan"
        );
        assert!(
            rail_hits_hold_after_reload(true, true, &before, &before, false),
            "an unchanged rail keeps routing"
        );
    }

    #[test]
    fn a_configure_without_a_request_still_opens_the_gate() {
        let mut life = StripLifecycle::new();
        // The compositor re-configured a mapped surface we did not
        // re-request: the ack landed, so a draw is legal.
        life.on_configure();
        life.mark_dirty();
        assert!(life.ready());
    }

    // -- T5: the drawer bridge (spans -> actual geometry -> replans) ------

    fn session_spans() -> DrawerSpans {
        DrawerSpans {
            top: frame::Span::CLOSED,
            corner: (0.0, 0.0),
            right: frame::Span { from: 296.0, to: 784.0, depth: 88.0, radius: 0.0 },
            bottom: frame::Span::CLOSED,
            bottom_radius: 0.0,
            left: frame::Span::CLOSED,
            osd: frame::Span::CLOSED,
            popout: frame::Span::CLOSED,
        }
    }

    fn pool_bytes(plan: &FramePlan) -> usize {
        EDGES
            .iter()
            .map(|edge| strip_pool_bytes(scale_rect(plan_edge(plan, *edge).buffer, 1)))
            .sum()
    }

    #[test]
    fn drawer_sizes_measure_from_the_real_panels() {
        // F15 T7: the controls drawer measures its level rows — all
        // three rows with a source available (14 + 3×36 + 2×12 + 14),
        // two without a mic (the row hides entirely).
        let mut model = dash_model();
        assert_eq!(measured_sizes(&model).controls_height, 160.0);
        model.audio.mic = DeviceState::default();
        assert_eq!(measured_sizes(&model).controls_height, 112.0);
        // The corner measures its center model: nothing at all without a
        // shown center (a closed corner has no drawer), the open header
        // plus the empty card with one and no rows, and the capped card
        // stack with rows.
        use crate::render::{CenterRow, NotifCenterModel};
        let mut bare = dash_model();
        bare.notif_center = None;
        assert_eq!(measured_sizes(&bare).notes_height, 0.0);
        bare.notif_center = Some(NotifCenterModel { dnd: false, rows: Vec::new() });
        assert_eq!(measured_sizes(&bare).notes_height, 18.0 + 32.0 + 8.0 + 48.0 + 16.0);
        let row = |summary: &str| CenterRow {
            summary: summary.into(),
            detail: "app · snippet".into(),
            when: "ahora".into(),
        };
        bare.notif_center =
            Some(NotifCenterModel { dnd: false, rows: vec![row("a"), row("b")] });
        // Two 58 px cards + one 8 px gap over the open header block.
        assert_eq!(measured_sizes(&bare).notes_height, 18.0 + 40.0 + 58.0 * 2.0 + 8.0 + 16.0);
        // Fixed contents keep their measured boxes (the launcher boots
        // at the reference's maxShown depth since F16 T4 — the draw
        // re-measures from the live typed state).
        let sizes = measured_sizes(&model);
        assert_eq!(sizes.launcher_height, launcher::measured_height(launcher::MAX_SHOWN));
        assert_eq!(sizes.dashboard, drawer::DASHBOARD_SIZE);
    }

    #[test]
    fn scale_span_lifts_every_component_once() {
        let span = frame::Span { from: 587.0, to: 1387.0, depth: 446.0, radius: 12.5 };
        assert_eq!(scale_span(span, 1), span);
        assert_eq!(
            scale_span(span, 2),
            frame::Span { from: 1174.0, to: 2774.0, depth: 892.0, radius: 25.0 }
        );
    }

    #[test]
    fn drawer_spans_land_in_both_geometries_with_the_corner_pinned_right() {
        let doc = scale_one_config();
        let mut logical = FrameGeometry::from_config(&doc, 1920, 1080).expect("logical");
        let mut device = device_geometry(&doc, (1920, 1080), 2).expect("device");
        let spans = DrawerSpans {
            corner: (60.0, 30.0),
            ..session_spans()
        };
        apply_drawer_spans(&mut logical, &mut device, &spans, 2);
        // Logical spans land verbatim; the corner pins to the top-right.
        assert_eq!(logical.right, spans.right);
        assert_eq!(
            logical.corner,
            frame::Span { from: 1860.0, to: 1920.0, depth: 30.0, radius: 0.0 }
        );
        // Device spans are lifted exactly once.
        assert_eq!(device.right, scale_span(spans.right, 2));
        assert_eq!(
            device.corner,
            frame::Span { from: 3720.0, to: 3840.0, depth: 60.0, radius: 0.0 }
        );
        // A closed corner snaps shut in both spaces.
        let mut shut = spans;
        shut.corner = (0.0, 0.0);
        apply_drawer_spans(&mut logical, &mut device, &shut, 2);
        assert_eq!(logical.corner, frame::Span::CLOSED);
        assert_eq!(device.corner, frame::Span::CLOSED);
    }

    #[test]
    fn an_open_then_closed_bridge_round_trips_to_the_exact_idle_plan() {
        // PRESERVE + bounded memory: the idle bridge reproduces the
        // untouched plan byte for byte, and closing a drawer returns to
        // it — so the pools' required capacity returns to what it was,
        // and T10's pool decision follows it back down (a shrink to the
        // exact idle bytes; see pool_bytes_follow_the_plan_across_a_drawer_cycle).
        let idle_geometry = preset_geometry();
        let idle = idle_geometry.plan();
        let idle_bytes = pool_bytes(&idle);
        let mut open_geometry = idle_geometry.clone();
        let mut open_device = idle_geometry.clone();
        apply_drawer_spans(&mut open_geometry, &mut open_device, &session_spans(), 1);
        let open = open_geometry.plan();
        assert!(open.right.buffer.width > idle.right.buffer.width, "the session deepens the plan");
        assert!(pool_bytes(&open) > idle_bytes, "an open drawer grows its edge's pool need");
        let mut back_geometry = idle_geometry.clone();
        let mut back_device = idle_geometry.clone();
        let shut = DrawerSpans { right: frame::Span::CLOSED, ..session_spans() };
        apply_drawer_spans(&mut back_geometry, &mut back_device, &shut, 1);
        assert_eq!(back_geometry.plan(), idle, "closing returns the exact idle plan");
        assert_eq!(pool_bytes(&back_geometry.plan()), idle_bytes, "no shrink, no drift");
    }

    // -- T5: pointer routing (hit decision + state transitions) ----------

    fn router_state() -> DrawerState {
        DrawerState::new(crate::desktop::MotionConfig {
            open_ms: 420,
            close_ms: 240,
            leave_ms: 220,
        })
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// Applies the decided events — the shell's apply loop, minus the
    /// Wayland.
    fn apply(state: &mut DrawerState, events: &[DrawerPointerEvent], now: Duration) {
        for event in events.iter().copied() {
            match event {
                DrawerPointerEvent::EdgeEnter(d) => state.edge_enter(d, now),
                DrawerPointerEvent::KeepPeek(d) => state.keep_peek(d),
                DrawerPointerEvent::EdgeLeave(d) => state.edge_leave(d, now),
                DrawerPointerEvent::Hover(d, hovering) => state.set_hover(d, hovering, now),
            }
        }
    }

    #[test]
    fn the_hit_decision_rides_contents_first_then_hot_edges() {
        let desktop = scale_one_config();
        let sizes = drawer::DrawerSizes::reference();
        let screen = (1920u32, 1080u32);
        let state = router_state();
        // Closed: the band hit is the hot edge, the wallpaper is nothing.
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (987.0, 3.0)),
            Some(DrawerHit::Edge(drawer::Drawer::Dashboard))
        );
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (987.0, 1077.0)),
            Some(DrawerHit::Edge(drawer::Drawer::Launcher))
        );
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (1917.0, 540.0)),
            Some(DrawerHit::Edge(drawer::Drawer::Osd)),
            "F16 S7: the right band peeks the OSD panel"
        );
        // And never the session buttons: outside the panel's vertical
        // extent the band opens nothing at all.
        assert_eq!(drawer_hit_at(&desktop, screen, &sizes, &state, (1917.0, 100.0)), None);
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (1917.0, 1000.0)),
            None,
            "the session drawer has no hot edge of its own"
        );
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (987.0, 540.0)),
            None,
            "wallpaper matches nothing"
        );
        // Between the dashboard and notes zones: plain band, no edge.
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (1450.0, 3.0)),
            None,
            "the gap between zones is plain frame"
        );
    }

    #[test]
    fn shown_contents_own_the_pointer_wherever_they_show() {
        let desktop = scale_one_config();
        let sizes = drawer::DrawerSizes::reference();
        let screen = (1920u32, 1080u32);
        let mut state = router_state();
        state.open_direct(drawer::Drawer::Dashboard, ms(0));
        state.tick(ms(1_000));
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (987.0, 100.0)),
            Some(DrawerHit::Contents(drawer::Drawer::Dashboard))
        );
        // In-band pixels over shown contents hover, they do not re-peek.
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &state, (987.0, 3.0)),
            Some(DrawerHit::Contents(drawer::Drawer::Dashboard))
        );
        // The notification corner is contents too.
        let mut notes = router_state();
        notes.open_direct(drawer::Drawer::Notifications, ms(0));
        notes.tick(ms(1_000));
        assert_eq!(
            drawer_hit_at(&desktop, screen, &sizes, &notes, (1900.0, 100.0)),
            Some(DrawerHit::Contents(drawer::Drawer::Notifications))
        );
    }

    #[test]
    fn hot_edges_off_lose_only_the_zones_not_the_contents() {
        let desktop = scale_one_config();
        let sizes = drawer::DrawerSizes::reference();
        let screen = (1920u32, 1080u32);
        let mut no_edges = desktop.clone();
        no_edges.hot_edges = false;
        let closed = router_state();
        assert_eq!(
            drawer_hit_at(&no_edges, screen, &sizes, &closed, (987.0, 3.0)),
            None,
            "hot_edges off closes the edge zones"
        );
        let mut open = router_state();
        open.open_direct(drawer::Drawer::Dashboard, ms(0));
        open.tick(ms(1_000));
        assert_eq!(
            drawer_hit_at(&no_edges, screen, &sizes, &open, (987.0, 100.0)),
            Some(DrawerHit::Contents(drawer::Drawer::Dashboard)),
            "drawers still hover when the edges are off"
        );
    }

    #[test]
    fn entering_a_hot_edge_peeks_and_repeated_motion_redecides_nothing() {
        let mut state = router_state();
        let enter = drawer_pointer_events(
            &state,
            None,
            Some(DrawerHit::Edge(drawer::Drawer::Dashboard)),
        );
        assert_eq!(
            enter,
            vec![DrawerPointerEvent::EdgeEnter(drawer::Drawer::Dashboard)]
        );
        apply(&mut state, &enter, ms(0));
        let resting = Some(DrawerHit::Edge(drawer::Drawer::Dashboard));
        // Wiggle on the edge: identical hits decide nothing, so the
        // peek's settled state cannot churn or arm anything.
        for _ in 0..3 {
            let again = drawer_pointer_events(&state, resting, resting);
            assert!(again.is_empty(), "repeated motion must not re-fire: {again:?}");
            apply(&mut state, &again, ms(1_000));
        }
        state.tick(ms(2_000));
        assert!(state.is_open(drawer::Drawer::Dashboard));
        assert_eq!(state.next_wakeup(), None, "a resting pointer arms nothing");
    }

    #[test]
    fn sliding_from_the_contents_to_the_edge_never_reopens_or_reverses() {
        let mut state = router_state();
        let peek = drawer_pointer_events(&state, None, Some(DrawerHit::Edge(drawer::Drawer::Session)));
        apply(&mut state, &peek, ms(0));
        state.tick(ms(1_000));
        let hover = drawer_pointer_events(
            &state,
            Some(DrawerHit::Edge(drawer::Drawer::Session)),
            Some(DrawerHit::Contents(drawer::Drawer::Session)),
        );
        assert_eq!(hover, vec![DrawerPointerEvent::Hover(drawer::Drawer::Session, true)]);
        apply(&mut state, &hover, ms(1_000));
        // The pointer slides back onto the edge band: the still-peeked
        // drawer only cancels a (nonexistent) deadline — never a close.
        let back = drawer_pointer_events(
            &state,
            Some(DrawerHit::Contents(drawer::Drawer::Session)),
            Some(DrawerHit::Edge(drawer::Drawer::Session)),
        );
        assert_eq!(back, vec![DrawerPointerEvent::KeepPeek(drawer::Drawer::Session)]);
        apply(&mut state, &back, ms(1_000));
        state.tick(ms(2_000));
        assert_eq!(state.progress(drawer::Drawer::Session), 1.0, "no reverse churn");
        assert!(state.is_open(drawer::Drawer::Session));
        assert_eq!(state.peeked(), Some(drawer::Drawer::Session));
        // Leaving from the edge (stale contents hover intact) still arms
        // the grace exactly once — the stale hover must not block it.
        let gone = drawer_pointer_events(&state, Some(DrawerHit::Edge(drawer::Drawer::Session)), None);
        apply(&mut state, &gone, ms(2_000));
        assert_eq!(state.next_wakeup(), Some(ms(2_220)));
    }

    #[test]
    fn entering_the_contents_cancels_an_armed_grace() {
        let mut state = router_state();
        let peek = drawer_pointer_events(
            &state,
            None,
            Some(DrawerHit::Edge(drawer::Drawer::Dashboard)),
        );
        apply(&mut state, &peek, ms(0));
        state.tick(ms(1_000));
        let gone = drawer_pointer_events(
            &state,
            Some(DrawerHit::Edge(drawer::Drawer::Dashboard)),
            None,
        );
        assert_eq!(gone, vec![DrawerPointerEvent::EdgeLeave(drawer::Drawer::Dashboard)]);
        apply(&mut state, &gone, ms(1_000));
        assert_eq!(state.next_wakeup(), Some(ms(1_220)), "the grace armed");
        // The pointer reaches the contents before the deadline.
        let back = drawer_pointer_events(
            &state,
            None,
            Some(DrawerHit::Contents(drawer::Drawer::Dashboard)),
        );
        assert_eq!(back, vec![DrawerPointerEvent::Hover(drawer::Drawer::Dashboard, true)]);
        apply(&mut state, &back, ms(1_100));
        assert_eq!(state.next_wakeup(), None, "hover cancelled the grace");
        state.tick(ms(5_000));
        state.expire_due_leave(ms(5_000));
        assert!(state.is_open(drawer::Drawer::Dashboard));
        assert_eq!(state.peeked(), Some(drawer::Drawer::Dashboard));
    }

    #[test]
    fn leaving_arms_the_grace_once_and_redundant_leaves_never_reset_it() {
        let mut state = router_state();
        let peek = drawer_pointer_events(&state, None, Some(DrawerHit::Edge(drawer::Drawer::Session)));
        apply(&mut state, &peek, ms(0));
        state.tick(ms(1_000));
        let gone = drawer_pointer_events(&state, Some(DrawerHit::Edge(drawer::Drawer::Session)), None);
        assert_eq!(gone, vec![DrawerPointerEvent::EdgeLeave(drawer::Drawer::Session)]);
        apply(&mut state, &gone, ms(1_000));
        assert_eq!(state.next_wakeup(), Some(ms(1_220)));
        // A second Leave — the pointer was already routed out of every
        // zone — decides nothing: the deadline is never restarted.
        let again = drawer_pointer_events(&state, None, None);
        assert!(again.is_empty(), "redundant leave must not re-arm: {again:?}");
        apply(&mut state, &again, ms(1_100));
        assert_eq!(state.next_wakeup(), Some(ms(1_220)), "no reset");
        state.expire_due_leave(ms(1_219));
        assert!(state.is_open(drawer::Drawer::Session), "one millisecond early");
        state.expire_due_leave(ms(1_220));
        assert!(!state.is_open(drawer::Drawer::Session));
    }

    #[test]
    fn leaving_modal_contents_arms_nothing() {
        let mut state = router_state();
        state.open_direct(drawer::Drawer::Dashboard, ms(0));
        let hover = drawer_pointer_events(
            &state,
            None,
            Some(DrawerHit::Contents(drawer::Drawer::Dashboard)),
        );
        apply(&mut state, &hover, ms(0));
        let out = drawer_pointer_events(
            &state,
            Some(DrawerHit::Contents(drawer::Drawer::Dashboard)),
            None,
        );
        assert_eq!(out, vec![DrawerPointerEvent::Hover(drawer::Drawer::Dashboard, false)]);
        apply(&mut state, &out, ms(1_000));
        state.tick(ms(1_000)); // retire the long-finished open leg
        assert_eq!(state.next_wakeup(), None, "a modal drawer never auto-closes");
        assert!(state.is_open(drawer::Drawer::Dashboard));
    }

    #[test]
    fn returning_to_the_edge_cancels_the_armed_grace() {
        let mut state = router_state();
        let peek = drawer_pointer_events(&state, None, Some(DrawerHit::Edge(drawer::Drawer::Launcher)));
        apply(&mut state, &peek, ms(0));
        state.tick(ms(1_000));
        let gone = drawer_pointer_events(&state, Some(DrawerHit::Edge(drawer::Drawer::Launcher)), None);
        apply(&mut state, &gone, ms(1_000));
        assert_eq!(state.next_wakeup(), Some(ms(1_220)));
        // The pointer re-enters the edge band: the reference's re-peek —
        // the deadline cancels, the peek stays, nothing re-animates.
        let back = drawer_pointer_events(&state, None, Some(DrawerHit::Edge(drawer::Drawer::Launcher)));
        assert_eq!(back, vec![DrawerPointerEvent::KeepPeek(drawer::Drawer::Launcher)]);
        apply(&mut state, &back, ms(1_100));
        assert_eq!(state.next_wakeup(), None, "the grace cancelled");
        assert_eq!(state.peeked(), Some(drawer::Drawer::Launcher));
        state.tick(ms(5_000));
        assert!(state.is_open(drawer::Drawer::Launcher));
    }

    #[test]
    fn a_direct_close_lets_the_hot_edge_reopen() {
        // L12 d: Escape/owner transfer closed the drawer but kept the peek,
        // so the pointer's next edge transition was KeepPeek (a no-op) and
        // the hot edge could never reopen it.
        let mut state = router_state();
        let enter = drawer_pointer_events(&state, None, Some(DrawerHit::Edge(drawer::Drawer::Launcher)));
        apply(&mut state, &enter, ms(0));
        state.tick(ms(1_000));
        state.close_direct(drawer::Drawer::Launcher, ms(1_000));
        assert_eq!(state.peeked(), None, "the direct close retires the peek");
        let leave = drawer_pointer_events(&state, Some(DrawerHit::Edge(drawer::Drawer::Launcher)), None);
        apply(&mut state, &leave, ms(1_000));
        let back = drawer_pointer_events(&state, None, Some(DrawerHit::Edge(drawer::Drawer::Launcher)));
        assert_eq!(back, vec![DrawerPointerEvent::EdgeEnter(drawer::Drawer::Launcher)]);
    }

    #[test]
    fn crossing_zones_switches_the_peek_and_a_modal_refuses_edges() {
        let mut state = router_state();
        let peek = drawer_pointer_events(
            &state,
            None,
            Some(DrawerHit::Edge(drawer::Drawer::Dashboard)),
        );
        apply(&mut state, &peek, ms(0));
        state.tick(ms(1_000));
        let cross = drawer_pointer_events(
            &state,
            Some(DrawerHit::Edge(drawer::Drawer::Dashboard)),
            Some(DrawerHit::Edge(drawer::Drawer::Session)),
        );
        assert_eq!(cross, vec![DrawerPointerEvent::EdgeEnter(drawer::Drawer::Session)]);
        apply(&mut state, &cross, ms(1_000));
        assert!(!state.is_open(drawer::Drawer::Dashboard), "other peek closed");
        assert_eq!(state.peeked(), Some(drawer::Drawer::Session));
        // A modal drawer refuses the edge arrival inside the model — the
        // event is emitted but the state ignores it.
        let mut modal = router_state();
        modal.open_direct(drawer::Drawer::Dashboard, ms(0));
        let refused = drawer_pointer_events(&modal, None, Some(DrawerHit::Edge(drawer::Drawer::Session)));
        assert_eq!(refused, vec![DrawerPointerEvent::EdgeEnter(drawer::Drawer::Session)]);
        apply(&mut modal, &refused, ms(1_000));
        assert_eq!(modal.peeked(), None, "modal blocks the peek");
        assert!(!modal.is_open(drawer::Drawer::Session));
        assert!(modal.is_open(drawer::Drawer::Dashboard));
    }

    #[test]
    fn a_stale_hover_never_survives_a_reroute() {
        let mut state = router_state();
        let peek = drawer_pointer_events(
            &state,
            None,
            Some(DrawerHit::Edge(drawer::Drawer::Notifications)),
        );
        apply(&mut state, &peek, ms(0));
        state.tick(ms(1_000));
        let hover = drawer_pointer_events(
            &state,
            Some(DrawerHit::Edge(drawer::Drawer::Notifications)),
            Some(DrawerHit::Contents(drawer::Drawer::Notifications)),
        );
        apply(&mut state, &hover, ms(1_000));
        assert!(state.hovered(drawer::Drawer::Notifications));
        // The pointer slides along the band into the dashboard zone: the
        // notes hover must clear with the reroute — a stale hover could
        // block a later leave arm forever.
        let slide = drawer_pointer_events(
            &state,
            Some(DrawerHit::Contents(drawer::Drawer::Notifications)),
            Some(DrawerHit::Edge(drawer::Drawer::Dashboard)),
        );
        assert_eq!(
            slide,
            vec![
                DrawerPointerEvent::EdgeEnter(drawer::Drawer::Dashboard),
                DrawerPointerEvent::Hover(drawer::Drawer::Notifications, false),
            ]
        );
        apply(&mut state, &slide, ms(1_000));
        assert!(!state.hovered(drawer::Drawer::Notifications));
        assert_eq!(state.peeked(), Some(drawer::Drawer::Dashboard));
    }

    #[test]
    fn a_reload_reapplies_live_drawer_spans_to_the_fresh_geometry() {
        // The policy the reload relies on: spans applied to a fresh
        // from-config geometry reproduce the same plan, so a scale or
        // mode change under an open drawer cannot snap it shut.
        let mut before = preset_geometry();
        let mut before_device = preset_geometry();
        apply_drawer_spans(&mut before, &mut before_device, &session_spans(), 1);
        let fresh = preset_geometry();
        assert_ne!(fresh.plan(), before.plan(), "the raw replan loses the drawer");
        let mut after = fresh.clone();
        let mut after_device = fresh.clone();
        apply_drawer_spans(&mut after, &mut after_device, &session_spans(), 1);
        assert_eq!(after.plan(), before.plan(), "the re-apply restores the drawer");
    }
    // -- F16 T3: the popout page on the left strip -------------------------

    use crate::audio::DeviceEntry;
    use crate::desktop::popout::{popout_pointer_events, Popout};

    /// A model whose audio carries the popout's device lists and whose
    /// rail has a focused window (an active window popout renders).
    fn popout_model() -> BarModel {
        let mut model = panels_model();
        model.audio.sinks = vec![
            DeviceEntry { name: "sink.a".into(), description: "Built-in Audio".into() },
            DeviceEntry { name: "sink.b".into(), description: "Headset".into() },
        ];
        model.audio.sources =
            vec![DeviceEntry { name: "src.a".into(), description: "Mono Fallback".into() }];
        model.audio.output.name = Some("sink.b".into());
        model.audio.mic.name = Some("src.a".into());
        model
    }

    /// The popout's settled spans: the box open on the preset profile at
    /// the item center 540.
    fn popout_spans() -> DrawerSpans {
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let mut drawers = DrawerState::new(desktop.motion.clone());
        drawers.focus_popout(
            Popout::Audio { device: crate::audio::Device::Output },
            540.0,
            Duration::from_secs(0),
        );
        drawers.tick(Duration::from_secs(10));
        drawer::frame_spans(&desktop, screen, &measured_sizes(&popout_model()), &drawers)
            .expect("an open popout plans")
    }

    #[test]
    fn the_popout_page_paints_into_the_left_strip_and_routes_presses() {
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let spans = popout_spans();
        assert!(spans.popout != frame::Span::CLOSED, "the box shows");
        assert_eq!(spans.left, frame::Span::CLOSED, "one left box at a time");
        let mut logical = FrameGeometry::from_config(&desktop, screen.0, screen.1).expect("plans");
        let mut device = logical.clone();
        apply_drawer_spans(&mut logical, &mut device, &spans, 1);
        let plan = logical.plan();
        let device_plan = device.plan();
        let strip = plan_edge(&plan, Edge::Left);
        let mut pixmap =
            tiny_skia::Pixmap::new(strip.buffer.width, strip.buffer.height).expect("canvas");
        let config = dash_config();
        assert!(frame::paint_strip(
            &mut pixmap,
            &device,
            plan_edge(&device_plan, Edge::Left),
            config.theme.bg
        ));
        let model = popout_model();
        let content = {
            // The content builder is the frame's private half; the
            // rehearsal builds the same audio page the frame would.
            render_popout::Content::Audio {
                sinks: model.audio.sinks.clone(),
                sources: model.audio.sources.clone(),
                default_sink: model.audio.output.name.clone(),
                default_source: model.audio.mic.name.clone(),
                volume: model.audio.output.volume,
                muted: model.audio.output.muted,
                available: model.audio.output.available,
            }
        };
        let (origin, shown) = controls_page_placement(spans.popout, logical.rail);
        let mut engine = TextEngine::new();
        let layout = paint_popout_page(
            &mut pixmap,
            &mut engine,
            &content,
            &config,
            origin,
            shown,
            1.0,
            1.0,
        )
        .expect("the shown popout paints and publishes");
        // The published rows are page rows translated by the origin —
        // the pages' strip-local convention.
        let page_layout = render_popout::layout_popout(&content);
        for (page_row, strip_row) in page_layout.rows.iter().zip(&layout.rows) {
            assert_eq!(
                strip_row.rect,
                (
                    page_row.rect.0 + origin.0,
                    page_row.rect.1 + origin.1,
                    page_row.rect.2,
                    page_row.rect.3
                )
            );
        }
        // A press on the drawn Headset row resolves to its device slot;
        // a press on the slider band resolves to the groove fraction.
        let headset = &layout.rows[1];
        let headset_slot = render_popout::Slot::Device {
            device: crate::audio::Device::Output,
            name: "sink.b".into(),
        };
        assert_eq!(headset.slot, headset_slot);
        let (cx, cy) = (
            headset.rect.0 + 40.0,
            headset.rect.1 + headset.rect.3 / 2.0,
        );
        assert_eq!(
            popout_slot_in(&layout, cx, cy),
            Some(PopoutSlot::Row(headset_slot)),
            "a row press resolves the drawn row's device"
        );
        let (groove, band) = layout.slider.expect("the audio page carries the slider");
        let fraction_press = popout_slot_in(&layout, groove.0 + groove.2 * 0.25, band.1 + band.3 / 2.0);
        assert!(
            matches!(fraction_press, Some(PopoutSlot::Volume(f)) if (f - 0.25).abs() < 1e-3),
            "a band press resolves the groove fraction: {fraction_press:?}"
        );
        // Off both rows and the band, the page answers nothing.
        assert_eq!(popout_slot_in(&layout, origin.0 + 8.0, origin.1 - 4.0), None);
    }

    #[test]
    fn popout_pointer_routing_rehearses_the_left_strip() {
        // The rail hover → popout → rail blank → off-strip cycle, the
        // pure router driven over the frame's own state.
        let desktop = scale_one_config();
        let screen = (1920u32, 1080u32);
        let mut drawers = DrawerState::new(desktop.motion.clone());
        let audio = Popout::Audio { device: crate::audio::Device::Output };
        // Onto the speaker: the box opens.
        let events = popout_pointer_events(drawers.popout(), None, Some(PopoutPointerHit::Rail(audio.clone())));
        assert_eq!(events.len(), 1);
        drawers.focus_popout(audio.clone(), 540.0, Duration::from_secs(0));
        drawers.tick(Duration::from_secs(10));
        // Into the box: hover cancels nothing (never armed) but sets the hover.
        let events = popout_pointer_events(drawers.popout(), Some(PopoutPointerHit::Rail(audio.clone())), Some(PopoutPointerHit::Box));
        assert_eq!(events, vec![crate::desktop::popout::PopoutPointerEvent::Hover(true)]);
        drawers.popout_hover(true, Duration::from_secs(10));
        // Off both: the hover leave arms the shared grace.
        let events = popout_pointer_events(drawers.popout(), Some(PopoutPointerHit::Box), None);
        assert_eq!(events, vec![crate::desktop::popout::PopoutPointerEvent::Hover(false)]);
        drawers.popout_hover(false, Duration::from_secs(10));
        assert_eq!(drawers.next_wakeup(), Some(Duration::from_secs(10) + Duration::from_millis(220)));
    }

    #[test]
    fn a_registered_menu_identity_rejects_late_and_empty_answers() {
        use TrayMenuAdoption::{Adopted, Empty, Stale};
        let source = (":1.42", "/MenuBar");
        assert_eq!(tray_menu_adoption(true, None, source, false), Adopted);
        assert_eq!(tray_menu_adoption(true, Some(source), source, false), Adopted);
        // A late answer from the menu the item used to own is dropped.
        assert_eq!(
            tray_menu_adoption(true, Some((":1.42", "/OldMenu")), source, false),
            Stale
        );
        // The popout switched away first.
        assert_eq!(tray_menu_adoption(false, None, source, false), Stale);
        // No visible row: never an empty box.
        assert_eq!(tray_menu_adoption(true, None, source, true), Empty);
        assert!(tray_source_matches(None, source));
        assert!(!tray_source_matches(Some(source), (":1.43", "/MenuBar")));
    }

    #[test]
    fn the_popout_box_never_extends_its_hover_over_the_rail() {
        // S13: the box hangs off the rail (rail..depth). A pointer on the
        // rail column decides the rail item at every height, even inside
        // the box's vertical range — the reference re-runs checkPopout.
        let span = frame::Span { from: 400.0, to: 700.0, depth: 340.0, radius: 25.0 };
        for y in [400.0, 540.0, 700.0] {
            assert!(
                !popout_box_contains(span, 60.0, (30.0, y)),
                "rail point y={y} is not the box"
            );
        }
        assert!(!popout_box_contains(span, 60.0, (59.9, 540.0)));
        assert!(popout_box_contains(span, 60.0, (60.0, 540.0)));
        assert!(popout_box_contains(span, 60.0, (200.0, 540.0)));
        assert!(!popout_box_contains(span, 60.0, (341.0, 540.0)), "past the depth");
        assert!(!popout_box_contains(span, 60.0, (200.0, 399.0)));
        // A closed box contains nothing.
        assert!(!popout_box_contains(frame::Span::CLOSED, 60.0, (60.0, 540.0)));
    }


    #[test]
    fn toast_hits_answer_strip_local_presses_fail_closed() {
        let hits = vec![
            (7u32, (100.0, 18.0, 338.0, 58.0)),
            (9u32, (100.0, 84.0, 338.0, 58.0)),
        ];
        assert_eq!(toast_hit_at(&hits, 100.0, 18.0), Some(7), "the top-left corner answers");
        assert_eq!(toast_hit_at(&hits, 438.0, 76.0), Some(7), "the bottom-right corner answers");
        assert_eq!(toast_hit_at(&hits, 200.0, 90.0), Some(9), "the second card answers");
        assert_eq!(toast_hit_at(&hits, 99.0, 40.0), None, "outside the cards: nothing routes");
        assert_eq!(toast_hit_at(&hits, 200.0, 80.0), None, "the list gap routes nothing");
        assert_eq!(
            toast_hit_at(&[], 200.0, 40.0),
            None,
            "no published layout: nothing routes (the fail-closed rule)"
        );
    }

    #[test]
    fn the_corner_has_one_owner_toasts_yield_to_the_drawer() {
        assert!(toasts_own_corner(false, 0.0), "rows + settled-shut drawer: toasts own");
        assert!(!toasts_own_corner(false, 0.5), "an easing drawer owns the corner");
        assert!(!toasts_own_corner(true, 0.0), "no rows: the drawer's rule stands");
    }

}