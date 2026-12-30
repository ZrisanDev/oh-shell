//! F16 T4 (S5, L16): the bottom launcher's OWN layer surface.
//!
//! Three blocked rounds proved the launcher could not keep riding the
//! bottom strip: the keyboard grab, its applied mirror, the click catcher
//! and the remap state outlived each other. This module moves the launcher
//! onto a surface of its own, created when the drawer opens and destroyed
//! when it closes: the strips never take the keyboard again, and no grab
//! state can outlive the page it belongs to.
//!
//! The surface is one full-output overlay per open launcher (the shell
//! arbitrates ONE owner, so at most one exists shell-wide). It owns:
//!
//! - **Drawing**: the launcher page (apps or the wallpaper carousel),
//!   painted at the bottom drawer's measured box.
//! - **The keyboard**: `KeyboardInteractivity::Exclusive` while it exists
//!   (the drawer is open), never on a strip.
//! - **The pointer**: its input region is the whole output once the
//!   launcher is ENGAGED (typed into, opened by click/logo), so a click
//!   outside the page closes the launcher and is consumed; an untouched
//!   hover peek's region is only the page plus the hot-edge path, so it
//!   catches no outside clicks and still closes when the pointer leaves.
//!
//! The pure policies below are pinned by tests: the desired surface state,
//! the lifecycle transitions, the input region and the press routing. The
//! live [`LauncherSurface`] only restates them against Wayland.

use smithay_client_toolkit::compositor::{CompositorState, Region, SurfaceData};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface, LayerSurfaceData,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::Shm;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

use super::window::commit_checked;

// ---------------------------------------------------------------------------
// Pure policies
// ---------------------------------------------------------------------------

/// Layer-shell namespace of the launcher's own surface.
pub const NAMESPACE: &str = "oh-shell-launcher-surface";
/// Shm slots per launcher pool (double-buffered, like every shell surface).
pub const POOL_SLOTS: usize = 2;

/// What the pointer may reach through the launcher surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LauncherInputScope {
    /// An untouched hover peek: the page plus the hot-edge path only. It
    /// never catches an outside click.
    Peek,
    /// A launcher the user typed into or opened by click/logo: the whole
    /// output, so a click outside the page closes it and is consumed.
    Engaged,
}

/// What the shell should have right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LauncherDesire {
    /// The drawer is open: the surface exists.
    pub present: bool,
    /// How much of the output its input region covers.
    pub scope: LauncherInputScope,
}

/// The launcher drawer's open/engage state as a surface desire. Closed
/// means absent (the surface is destroyed, never null-buffered); open
/// means present, and only an engaged launcher widens its input.
pub fn launcher_desire(open: bool, engaged: bool) -> LauncherDesire {
    LauncherDesire {
        present: open,
        scope: if open && engaged {
            LauncherInputScope::Engaged
        } else {
            LauncherInputScope::Peek
        },
    }
}

/// What a live surface currently is: its input scope and whether it
/// belongs to the output the launcher owner sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceState {
    pub scope: LauncherInputScope,
    pub owner_matches: bool,
}

/// One lifecycle decision against the desire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceAction {
    /// Nothing to do.
    Keep,
    /// Create the surface (and its initial bufferless commit).
    Create,
    /// Destroy the surface (drop the layer surface, not a null-buffer).
    Destroy,
    /// The owner moved to another output: destroy, then create there.
    Recreate,
    /// Same surface, wider or narrower input region.
    InputChanged,
}

/// The lifecycle transition: create when an open launcher has no surface,
/// destroy when a closed one still has it, recreate on an owner transfer
/// and re-apply the input region when only the scope moved. Pure so the
/// transition table is pinned without Wayland.
pub fn surface_action(desire: LauncherDesire, current: Option<SurfaceState>) -> SurfaceAction {
    match current {
        None if !desire.present => SurfaceAction::Keep,
        None => SurfaceAction::Create,
        Some(_) if !desire.present => SurfaceAction::Destroy,
        Some(state) if !state.owner_matches => SurfaceAction::Recreate,
        Some(state) if state.scope != desire.scope => SurfaceAction::InputChanged,
        Some(_) => SurfaceAction::Keep,
    }
}

/// The launcher surface's input region (output-local logical px).
///
/// - An ENGAGED launcher covers the whole output.
/// - An untouched peek covers the page and the hot-edge path (deduplicated
///   when the edge lies inside the page), clipped to the output.
/// - Nothing known yet yields an EMPTY region, never the protocol default
///   (an unset input region is the whole surface: an invisible blocker).
pub fn input_rects(
    screen: (u32, u32),
    scope: LauncherInputScope,
    page: Option<(i32, i32, u32, u32)>,
    hot_edge: Option<(i32, i32, u32, u32)>,
) -> Vec<(i32, i32, u32, u32)> {
    let (w, h) = (screen.0 as i32, screen.1 as i32);
    if w <= 0 || h <= 0 {
        return Vec::new();
    }
    if scope == LauncherInputScope::Engaged {
        return vec![(0, 0, w as u32, h as u32)];
    }
    let clip = |rect: (i32, i32, u32, u32)| -> Option<(i32, i32, u32, u32)> {
        let (x, y, rw, rh) = rect;
        let x0 = x.max(0).min(w);
        let y0 = y.max(0).min(h);
        let x1 = x.saturating_add(rw as i32).max(0).min(w);
        let y1 = y.saturating_add(rh as i32).max(0).min(h);
        (x1 > x0 && y1 > y0).then_some((x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
    };
    let contains = |outer: &(i32, i32, u32, u32), inner: &(i32, i32, u32, u32)| {
        inner.0 >= outer.0
            && inner.1 >= outer.1
            && inner.0 + inner.2 as i32 <= outer.0 + outer.2 as i32
            && inner.1 + inner.3 as i32 <= outer.1 + outer.3 as i32
    };
    let mut out = Vec::new();
    if let Some(page) = page.and_then(clip) {
        out.push(page);
    }
    if let Some(edge) = hot_edge.and_then(clip) {
        if !out.iter().any(|rect| contains(rect, &edge)) {
            out.push(edge);
        }
    }
    out
}

/// What a pointer press on the launcher surface means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressRoute {
    /// A drawn row: the caller runs the row's own action.
    Row,
    /// Inside the page (or an untouched peek): keep the launcher.
    Inside,
    /// Outside an engaged launcher: close it and consume the click.
    Outside,
}

/// The press routing rule: rows route first; a press that missed every row
/// keeps the launcher when it lands inside the page OR the launcher is
/// still an untouched peek (which catches no outside clicks at all); only
/// an engaged launcher's outside press dismisses. Pure.
pub fn press_route(has_slot: bool, inside_page: bool, engaged: bool) -> PressRoute {
    if has_slot {
        PressRoute::Row
    } else if inside_page || !engaged {
        PressRoute::Inside
    } else {
        PressRoute::Outside
    }
}

// ---------------------------------------------------------------------------
// Live surface
// ---------------------------------------------------------------------------

/// One output-local logical input rectangle `(x, y, width, height)`.
pub type InputRect = (i32, i32, u32, u32);

/// The launcher surface's committed page state: the ONE place that decides
/// whether a frame is due and whether the committed buffer may keep input and
/// the keyboard. The repaint REQUEST itself is the owning desktop frame's
/// launcher dirty flag (`launcher_dirty`), never duplicated here: every change
/// (typing, selection, hover, wheel, a landed scan or thumbnail, a theme or
/// animation step, a configure) marks that one flag, and this state only
/// records what was actually committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherPage {
    size: (u32, u32),
    configured: bool,
    /// The surface size the visible buffer was painted for. `None` means no
    /// page is visible in the current buffer: never painted, a failed paint,
    /// a configure at a new size, or a retired surface.
    published: Option<(u32, u32)>,
    scope: LauncherInputScope,
}

impl LauncherPage {
    pub fn new() -> Self {
        Self {
            size: (0, 0),
            configured: false,
            published: None,
            scope: LauncherInputScope::Peek,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn is_configured(&self) -> bool {
        self.configured
    }

    /// Adopts a configure. A size change invalidates the visible page (the
    /// buffer was painted for the old size), so input and the keyboard are
    /// released until a page is painted again. Returns whether the size
    /// changed.
    pub fn configure(&mut self, size: (u32, u32)) -> bool {
        self.configured = true;
        if size == self.size {
            return false;
        }
        self.size = size;
        self.published = None;
        true
    }

    /// One frame is due exactly when the surface can paint AND the owning
    /// frame asked for a repaint. There is no second request flag: the
    /// frame's launcher dirty state is the only source of truth.
    pub fn wants_frame(&self, dirty: bool) -> bool {
        self.configured && dirty && self.size.0 > 0 && self.size.1 > 0
    }

    /// A page is visible only when the committed buffer was painted for the
    /// CURRENT surface size.
    pub fn visible(&self) -> bool {
        self.size.0 > 0 && self.size.1 > 0 && self.published == Some(self.size)
    }

    pub fn scope(&self) -> LauncherInputScope {
        self.scope
    }

    pub fn set_scope(&mut self, scope: LauncherInputScope) {
        self.scope = scope;
    }

    /// One committed paint outcome: only a painted page becomes visible; a
    /// failed paint retires it (input and keyboard follow `visible`).
    pub fn commit(&mut self, painted: bool) {
        self.published = painted.then_some(self.size);
    }

    pub fn retire(&mut self) {
        self.published = None;
    }

    /// The input region a committed page may keep: nothing while no page is
    /// visible (fail closed), the policy rects otherwise.
    pub fn input(&self, page: Option<InputRect>, hot_edge: Option<InputRect>) -> Vec<InputRect> {
        if !self.visible() {
            return Vec::new();
        }
        input_rects(self.size, self.scope, page, hot_edge)
    }
}

/// The launcher's live overlay: one layer surface, its shm pool, the
/// committed input region and the last configured size. Dropping it
/// destroys the layer surface (SCTK's `Drop` sends the layer-surface
/// destroy), which is exactly the close path: no null-buffered leftovers.
pub struct LauncherSurface {
    layer: LayerSurface,
    output: Option<wl_output::WlOutput>,
    pool: Option<SlotPool>,
    pool_bytes: usize,
    scratch: Option<tiny_skia::Pixmap>,
    /// The committed input region (kept alive: `Region` destroys the
    /// wl_region on drop).
    region: Option<Region>,
    input: Vec<InputRect>,
    /// The ONE page state: size, visibility and scope. Input and the
    /// keyboard follow it; the repaint request lives in the owner frame.
    page: LauncherPage,
    /// Whether the surface currently asks for the keyboard (what was last
    /// requested, applied on the next commit).
    keyboard: bool,
    /// A buffer was committed at least once (region commits are live).
    mapped: bool,
}

impl LauncherSurface {
    /// Creates the overlay and requests its first configure with a
    /// bufferless commit (the correct initial-commit handshake). Anchored
    /// on all four edges with a zero size: the compositor fills the output.
    pub fn new<D>(
        compositor: &CompositorState,
        layer_shell: &LayerShell,
        qh: &QueueHandle<D>,
        output: Option<wl_output::WlOutput>,
    ) -> Self
    where
        D: Dispatch<wl_surface::WlSurface, SurfaceData<()>>
            + Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceData>
            + 'static,
    {
        let surface = compositor.create_surface(qh);
        let layer = layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some(NAMESPACE),
            output.as_ref(),
        );
        layer.set_anchor(Anchor::all());
        layer.set_margin(0, 0, 0, 0);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        // No keyboard until a page is actually visible: the draw takes it
        // together with the first committed page, and a failed paint never
        // leaves an invisible Exclusive surface behind.
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        // Anchored on every edge, so the compositor-assigned 0x0 is valid
        // (the one commit gate: both axes carry their opposite anchors).
        commit_checked(&layer, Anchor::all(), (0, 0));
        Self {
            layer,
            output,
            pool: None,
            pool_bytes: 0,
            scratch: None,
            region: None,
            input: Vec::new(),
            page: LauncherPage::new(),
            keyboard: false,
            mapped: false,
        }
    }

    /// Whether `layer` is this surface (configure/closed routing).
    pub fn owns(&self, layer: &LayerSurface) -> bool {
        self.layer == *layer
    }

    /// Whether `surface` is this surface's wl_surface (pointer/keyboard
    /// identity, resolved fresh per event).
    pub fn owns_surface(&self, surface: &wl_surface::WlSurface) -> bool {
        self.layer.wl_surface().id() == surface.id()
    }

    /// Whether this surface rides `output` (owner transfer teardown).
    pub fn output_matches(&self, output: Option<&wl_output::WlOutput>) -> bool {
        self.output.as_ref() == output
    }

    /// The compositor's configure: adopt the real size. A zero dimension
    /// falls back to the last known size (the fill anchor reports nonzero
    /// extents on a real output). Returns whether it was a size change.
    pub fn configure(&mut self, new_size: (u32, u32)) -> bool {
        let last = self.page.size();
        let size = (
            if new_size.0 == 0 { last.0 } else { new_size.0 },
            if new_size.1 == 0 { last.1 } else { new_size.1 },
        );
        let changed = self.page.configure(size);
        if changed {
            // The pool and canvas follow the configured size.
            self.pool = None;
            self.pool_bytes = 0;
            self.scratch = None;
        }
        changed
    }

    /// The compositor's last configured logical size.
    pub fn size(&self) -> (u32, u32) {
        self.page.size()
    }

    /// The input region this surface may keep right now: nothing without a
    /// visible page, the page/hot-edge policy otherwise.
    pub fn input(
        &self,
        page: Option<InputRect>,
        hot_edge: Option<InputRect>,
    ) -> Vec<InputRect> {
        self.page.input(page, hot_edge)
    }

    /// The input scope the surface last spoke.
    pub fn scope(&self) -> LauncherInputScope {
        self.page.scope()
    }

    /// Records the input scope (the region itself goes through
    /// [`Self::set_input`]).
    pub fn set_scope(&mut self, scope: LauncherInputScope) {
        self.page.set_scope(scope);
    }

    /// Whether a frame is owed: the surface is configured and the OWNER
    /// FRAME asked for a repaint. Never a surface-local request flag.
    pub fn wants_draw(&self, dirty: bool) -> bool {
        self.page.wants_frame(dirty)
    }

    /// Requests the keyboard (applied on the next commit). Returns whether
    /// the request changed.
    fn set_keyboard(&mut self, exclusive: bool) -> bool {
        if self.keyboard == exclusive {
            return false;
        }
        self.keyboard = exclusive;
        self.layer.set_keyboard_interactivity(if exclusive {
            KeyboardInteractivity::Exclusive
        } else {
            KeyboardInteractivity::None
        });
        true
    }

    /// Replaces the input region. Before the first mapped frame it is only
    /// remembered (the first buffer commit applies it together, so a
    /// bufferless region-only commit can never unmap the surface); once
    /// mapped it is committed at once. Without a visible page the region is
    /// EMPTY and the keyboard is released, whatever the caller computed (the
    /// configure-before-output-update order included): fail closed. Returns
    /// whether the region changed.
    pub fn set_input(&mut self, compositor: &CompositorState, rects: Vec<InputRect>) -> bool {
        let visible = self.page.visible();
        let rects = if visible { rects } else { Vec::new() };
        // Keyboard first: even a failed region allocation must never keep
        // the keyboard without a visible page.
        let keyboard_changed = self.set_keyboard(visible);
        let region_changed = if self.region.is_some() && self.input == rects {
            false
        } else {
            let Ok(region) = Region::new(compositor) else {
                // Fail closed: keep the old region (or none, which blocks the
                // first draw) rather than falling back to the whole surface.
                return false;
            };
            for (x, y, width, height) in &rects {
                region.add(*x, *y, *width as i32, *height as i32);
            }
            self.region = Some(region);
            self.input = rects;
            true
        };
        if self.mapped && (region_changed || keyboard_changed) {
            if region_changed {
                if let Some(region) = self.region.as_ref() {
                    let surface = self.layer.wl_surface();
                    surface.set_input_region(Some(region.wl_region()));
                }
            }
            // The launcher is anchored on every edge: any size (its
            // (0, 0) request included) commits validly.
            commit_checked(&self.layer, Anchor::all(), (0, 0));
        }
        region_changed
    }

    /// Releases everything a page owns: no input, no keyboard. Called when
    /// a paint fails (or before one is known to succeed), so an invisible
    /// Exclusive overlay can never survive a configure/output race.
    pub fn release_control(&mut self, compositor: &CompositorState) {
        self.page.retire();
        self.set_input(compositor, Vec::new());
    }

    /// Paints and commits one frame at the configured size. `paint` draws
    /// into the full-output RGBA canvas (device pixels) and returns false
    /// when there is nothing to show: no buffer is committed then, so the
    /// previous frame (or no frame) stays and the page state stays/returns
    /// not visible (input and keyboard release). A missing input region
    /// refuses the draw (fail closed: never a surface with the default whole
    /// input).
    pub fn draw<F>(&mut self, shm: &Shm, scale: u32, paint: F) -> bool
    where
        F: FnOnce(&mut tiny_skia::Pixmap) -> bool,
    {
        let size = self.page.size();
        if !self.page.is_configured() || size.0 == 0 || size.1 == 0 {
            return false;
        }
        if self.region.is_none() {
            return false;
        }
        let scale = scale.max(1);
        let (width, height) = (size.0 * scale, size.1 * scale);
        let stride = (width * 4) as i32;
        let bytes = width as usize * height as usize * 4 * POOL_SLOTS;
        if self.pool.is_none() || self.pool_bytes != bytes {
            match SlotPool::new(bytes, shm) {
                Ok(pool) => {
                    self.pool = Some(pool);
                    self.pool_bytes = bytes;
                }
                Err(err) => {
                    eprintln!("oh-shell launcher: cannot create the surface pool: {err}");
                    self.page.commit(false);
                    return false;
                }
            }
        }
        let reuse = matches!(
            self.scratch.as_ref(),
            Some(pixmap) if pixmap.width() == width && pixmap.height() == height
        );
        if !reuse {
            self.scratch = tiny_skia::Pixmap::new(width, height);
        }
        let Some(pixmap) = self.scratch.as_mut() else {
            self.page.commit(false);
            return false;
        };
        pixmap.fill(tiny_skia::Color::TRANSPARENT);
        if !paint(pixmap) {
            // Nothing painted: keep the last committed frame but never claim
            // the page is visible (input and keyboard release).
            self.page.commit(false);
            return false;
        }
        let Some(pool) = self.pool.as_mut() else {
            self.page.commit(false);
            return false;
        };
        let (buffer, canvas) = match pool.create_buffer(
            width as i32,
            height as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("oh-shell launcher: cannot create the surface buffer: {err}");
                self.page.commit(false);
                return false;
            }
        };
        rgba_to_bgra(pixmap.data(), canvas);
        if let Err(err) = buffer.attach_to(self.layer.wl_surface()) {
            eprintln!("oh-shell launcher: cannot attach the surface buffer: {err}");
            self.page.commit(false);
            return false;
        }
        // The page becomes visible with this commit: the keyboard and the
        // input region are committed together with it.
        self.set_keyboard(true);
        let surface = self.layer.wl_surface();
        surface.set_buffer_scale(scale as i32);
        if let Some(region) = self.region.as_ref() {
            surface.set_input_region(Some(region.wl_region()));
        }
        surface.damage_buffer(0, 0, width as i32, height as i32);
        commit_checked(&self.layer, Anchor::all(), (0, 0));
        self.mapped = true;
        self.page.commit(true);
        true
    }
}

/// Straight-alpha RGBA to wl_shm `ARGB8888` (little-endian BGRA); the canvas
/// may be longer than the pixmap and that padding stays untouched.
fn rgba_to_bgra(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_launcher_needs_no_surface() {
        let closed = launcher_desire(false, false);
        assert!(!closed.present, "a closed drawer has no surface");
        assert_eq!(surface_action(closed, None), SurfaceAction::Keep);
    }

    #[test]
    fn an_open_peek_is_present_and_engaging_widens_the_scope() {
        let peek = launcher_desire(true, false);
        assert!(peek.present);
        assert_eq!(peek.scope, LauncherInputScope::Peek);
        let engaged = launcher_desire(true, true);
        assert!(engaged.present);
        assert_eq!(engaged.scope, LauncherInputScope::Engaged);
        // Engagement only matters while open.
        assert_eq!(
            launcher_desire(false, true).scope,
            LauncherInputScope::Peek,
            "a closed launcher never claims the engaged scope"
        );
    }

    #[test]
    fn lifecycle_creates_recreates_and_destroys() {
        let open = launcher_desire(true, false);
        let engaged = launcher_desire(true, true);
        let closed = launcher_desire(false, false);
        assert_eq!(surface_action(open, None), SurfaceAction::Create);
        assert_eq!(
            surface_action(
                open,
                Some(SurfaceState { scope: LauncherInputScope::Peek, owner_matches: true })
            ),
            SurfaceAction::Keep
        );
        assert_eq!(
            surface_action(
                engaged,
                Some(SurfaceState { scope: LauncherInputScope::Peek, owner_matches: true })
            ),
            SurfaceAction::InputChanged,
            "engaging only widens the input region on the same surface"
        );
        assert_eq!(
            surface_action(
                open,
                Some(SurfaceState { scope: LauncherInputScope::Peek, owner_matches: false })
            ),
            SurfaceAction::Recreate,
            "an owner transfer never reuses the old output's surface"
        );
        assert_eq!(
            surface_action(
                closed,
                Some(SurfaceState { scope: LauncherInputScope::Engaged, owner_matches: true })
            ),
            SurfaceAction::Destroy,
            "closing destroys the surface, it never null-buffers it"
        );
    }

    #[test]
    fn a_closing_launcher_destroys_even_an_ownerless_surface() {
        let closed = launcher_desire(false, false);
        assert_eq!(
            surface_action(
                closed,
                Some(SurfaceState { scope: LauncherInputScope::Engaged, owner_matches: false })
            ),
            SurfaceAction::Destroy,
            "closing wins over an owner transfer: there is nothing to recreate"
        );
    }

    #[test]
    fn an_owner_transfer_wins_over_a_scope_change() {
        let engaged = launcher_desire(true, true);
        assert_eq!(
            surface_action(
                engaged,
                Some(SurfaceState { scope: LauncherInputScope::Peek, owner_matches: false })
            ),
            SurfaceAction::Recreate,
            "never widen the old output's surface: recreate on the new owner first"
        );
    }

    #[test]
    fn input_region_is_the_page_and_hot_edge_until_engaged() {
        let screen = (1920, 1080);
        let page = Some((600, 700, 680, 380));
        let edge = Some((600, 1074, 680, 6));
        assert_eq!(
            input_rects(screen, LauncherInputScope::Peek, page, edge),
            vec![(600, 700, 680, 380)],
            "the hot-edge path inside the page deduplicates"
        );
        let short_page = Some((600, 1070, 680, 2));
        assert_eq!(
            input_rects(screen, LauncherInputScope::Peek, short_page, edge),
            vec![(600, 1070, 680, 2), (600, 1074, 680, 6)],
            "an early (shallow) page keeps the hot edge reachable"
        );
        assert_eq!(
            input_rects(screen, LauncherInputScope::Engaged, page, edge),
            vec![(0, 0, 1920, 1080)],
            "an engaged launcher owns the whole output"
        );
        assert!(
            input_rects(screen, LauncherInputScope::Peek, None, None).is_empty(),
            "nothing known is an empty region, never the whole surface"
        );
        assert_eq!(
            input_rects((100, 100), LauncherInputScope::Peek, Some((-10, 90, 200, 30)), None),
            vec![(0, 90, 100, 10)],
            "rects clip to the output"
        );
    }

    #[test]
    fn a_degenerate_screen_yields_an_empty_region() {
        for scope in [LauncherInputScope::Peek, LauncherInputScope::Engaged] {
            assert!(
                input_rects((0, 0), scope, Some((0, 0, 10, 10)), None).is_empty(),
                "{scope:?}: a zero-sized output has no input"
            );
        }
    }

    #[test]
    fn a_peek_with_no_page_still_keeps_the_hot_edge_reachable() {
        assert_eq!(
            input_rects((100, 100), LauncherInputScope::Peek, None, Some((10, 94, 20, 6))),
            vec![(10, 94, 20, 6)],
            "before the first page frame the edge alone must still open the drawer"
        );
    }

    #[test]
    fn presses_route_rows_inside_and_only_engaged_outside() {
        assert_eq!(press_route(true, false, false), PressRoute::Row);
        assert_eq!(press_route(true, true, true), PressRoute::Row);
        assert_eq!(press_route(false, true, true), PressRoute::Inside);
        assert_eq!(press_route(false, true, false), PressRoute::Inside);
        assert_eq!(
            press_route(false, false, false),
            PressRoute::Inside,
            "an untouched peek catches no outside click"
        );
        assert_eq!(press_route(false, false, true), PressRoute::Outside);
    }

    #[test]
    fn a_page_repaints_across_open_paint_type_repaint() {
        // The real decision sequence: the frame's dirty flag is the only
        // repaint request, and only a committed paint makes the page visible
        // (input and keyboard follow it).
        let mut page = LauncherPage::new();
        // Open: the surface exists but is not configured yet. Nothing paints.
        assert!(!page.wants_frame(true), "unconfigured never paints");
        assert!(!page.visible());
        // Configure at the output size: it becomes paintable, but a
        // configure alone is not a repaint request.
        assert!(page.configure((1920, 1080)));
        page.set_scope(LauncherInputScope::Engaged);
        assert!(!page.wants_frame(false), "configure is not the request");
        // The open drive marks the frame dirty: the first paint is due.
        assert!(page.wants_frame(true));
        // Paint commits and publishes: the page is visible, the request is
        // consumed by the frame (not by this state).
        page.commit(true);
        assert!(page.visible());
        assert!(
            !page.input(None, None).is_empty(),
            "an engaged full-output page keeps its whole input"
        );
        // Typing marks the same frame flag again: a repaint is due even
        // though the surface itself saw no configure.
        assert!(page.wants_frame(true), "typing must repaint");
        // A failed repaint never claims the page: input and keyboard release.
        page.commit(false);
        assert!(!page.visible());
        assert!(page.input(Some((0, 0, 10, 10)), None).is_empty());
        assert!(page.wants_frame(true), "a failed paint keeps the request");
        // The retried paint publishes the fresh page.
        page.commit(true);
        assert!(page.visible());
        // A configure at a new size invalidates the old buffer: no input
        // until the page is painted at the new size, whatever the order of
        // configure and output update.
        assert!(page.configure((1280, 800)));
        assert!(!page.visible());
        assert!(page.input(Some((0, 0, 10, 10)), None).is_empty());
        assert!(page.wants_frame(true));
        page.commit(true);
        assert!(page.visible());
        assert_eq!(page.size(), (1280, 800));
    }

    #[test]
    fn an_unconfigured_or_zero_sized_page_never_keeps_input() {
        let mut page = LauncherPage::new();
        page.set_scope(LauncherInputScope::Engaged);
        assert!(page.input(Some((0, 0, 100, 100)), None).is_empty());
        page.configure((0, 0));
        page.commit(true);
        assert!(!page.visible(), "a zero-sized surface has no page");
        assert!(page.input(Some((0, 0, 100, 100)), None).is_empty());
        page.retire();
        assert!(!page.visible());
    }
}
