//! F13 T3 — the OSD's Wayland overlay: geometry, configure lifecycle, pooled
//! painting and hiding. No state decisions live here — [`super::Osd`] owns
//! what shows and when — this module only makes the pixels appear and go
//! away. It stays self-contained (only `super::view` + external crates,
//! never `crate::` items) so the `osd_view` integration harness, which
//! includes `osd.rs` through `#[path]`, compiles the whole module tree.
//!
//! The surface itself is created by the shell (main.rs, the same place that
//! creates the bar and banner surfaces — naming the layer-shell proxy type
//! would need a dependency the shell does not carry) and handed over here.
//!
//! Surface contract (S1-S3): passive `Layer::Overlay` pill anchored to the
//! bottom edge only — the unanchored horizontal edges center it — with
//! breathing-room margin, an empty pointer input region (the compositor
//! never routes pointer events to it; fail-closed: no region, no overlay)
//! and no keyboard interactivity, no exclusive-zone reservation, unmapped
//! by a null-buffer commit while hidden, and a correct configure lifecycle:
//! the first show commits without a buffer and waits for the compositor's
//! configure before attaching the painted frame, repeated shows while a
//! configure is outstanding never re-commit (the newest pending frame
//! paints on arrival), and every show re-asserts geometry (an unmap makes
//! the compositor forget anchor and margins — the tray menu's lesson).
//! Units: `set_size` and composites are LOGICAL (buffer scale is set),
//! buffers and damage are device pixels — one pure [`geometry`] policy
//! pins both. HiDPI: the buffer is `device_size()` device pixels behind
//! `set_buffer_scale`, exactly the bar/banner convention.

use super::view::{OsdStyle, OsdView};
use super::OsdKind;
use smithay_client_toolkit::compositor::{CompositorState, Region};
use smithay_client_toolkit::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerSurface};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::Shm;
use wayland_client::protocol::wl_shm;

/// Extra room between the pill and the screen's bottom edge (logical px) —
/// the "breathing room" that keeps the OSD from hugging the bezel.
pub const OSD_BOTTOM_MARGIN: i32 = 16;

/// Surface geometry policy for `scale`. `set_buffer_scale` means the layer
/// surface lives in LOGICAL units — what `set_size` sends and what the
/// compositor configures back — while buffers are device pixels (logical
/// × scale) and the pool holds exactly those bytes, scale applied once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Logical surface size: `set_size`, and the size the compositor's
    /// configure reports.
    pub logical: (u32, u32),
    /// Device-pixel buffer behind the surface's buffer scale: what the
    /// painter allocates and `damage_buffer` speaks.
    pub device: (u32, u32),
    /// Double-buffered pool capacity in bytes (`device` bytes × 2 slots).
    pub pool_bytes: usize,
}

/// The OSD's geometry at `scale`: the view's logical constants for the
/// surface, their scale multiple for the buffer.
pub fn geometry(scale: u32) -> Geometry {
    let logical = (super::view::OSD_WIDTH as u32, super::view::OSD_HEIGHT as u32);
    let device = (
        (super::view::OSD_WIDTH * scale as f32).ceil() as u32,
        (super::view::OSD_HEIGHT * scale as f32).ceil() as u32,
    );
    Geometry {
        logical,
        device,
        pool_bytes: device.0 as usize * device.1 as usize * 4 * 2,
    }
}

/// What a show or configure state change needs from the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsdConfigureAction {
    /// Attach a buffer at the configured size.
    Draw,
    /// Commit without a buffer and wait for the configure.
    Reconfigure,
    /// No surface action needed right now (hidden, or a request already
    /// outstanding).
    Ignore,
}

/// Configure lifecycle of the OSD surface. Same shape as the notification
/// banner's: a layer surface must ack its initial configure before a buffer
/// can be attached, unmapping (hiding) makes the compositor forget that ack,
/// bufferless commits request a fresh configure, and only the configure for
/// the latest request draws.
#[derive(Debug)]
pub struct OsdConfigure {
    /// Size the compositor configured for the mapped surface (informational:
    /// layer-shell sizes are hints and this fixed-size client draws at its
    /// own geometry).
    configured: Option<(u32, u32)>,
    /// Size of the latest bufferless commit still waiting for its configure.
    requested: Option<(u32, u32)>,
    /// The OSD is shown; a configure for a hidden surface is stale.
    visible: bool,
    /// The client's fixed logical geometry: shows and the spam guard match
    /// against it, never against a compositor hint (which is not owed a
    /// follow-up configure on a mapped surface).
    fixed: (u32, u32),
}

impl Default for OsdConfigure {
    /// The view's logical constants, for default-geometry harnesses.
    fn default() -> Self {
        Self::new((super::view::OSD_WIDTH as u32, super::view::OSD_HEIGHT as u32))
    }
}

impl OsdConfigure {
    /// A lifecycle for the client's `fixed` logical geometry.
    pub fn new(fixed: (u32, u32)) -> Self {
        Self { configured: None, requested: None, visible: false, fixed }
    }

    /// What showing the OSD at `size` requires.
    pub fn show(&mut self, size: (u32, u32)) -> OsdConfigureAction {
        self.visible = true;
        if self.requested == Some(size) {
            // A configure for exactly this size is already outstanding:
            // frequent updates before it lands must not spam bufferless
            // commits — the newest pending frame paints when it arrives.
            OsdConfigureAction::Ignore
        } else if self.requested.is_none() && self.configured.is_some() && size == self.fixed {
            // Mapped at the client's fixed geometry: draw at once — even
            // after a hint landed, which is not owed a configure.
            OsdConfigureAction::Draw
        } else {
            self.requested = Some(size);
            OsdConfigureAction::Reconfigure
        }
    }

    /// What the compositor's configure for `size` requires. R3-1: an
    /// unspecified (zero) dimension lets the client pick — resolve it
    /// against the outstanding request, else the last configure, else the
    /// fixed geometry. Every visible configure then LANDS (clearing the
    /// request and drawing); refusing one starves every later show. Only a
    /// hidden surface's configure stays stale, and the record never changes
    /// what the client draws: the fixed-size buffer is the client's choice.
    pub fn configure(&mut self, size: (u32, u32)) -> OsdConfigureAction {
        if !self.visible {
            self.configured = None;
            self.requested = None;
            return OsdConfigureAction::Ignore;
        }
        let base = self.requested.or(self.configured).unwrap_or(self.fixed);
        let resolved = (
            if size.0 == 0 { base.0 } else { size.0 },
            if size.1 == 0 { base.1 } else { size.1 },
        );
        self.requested = None;
        self.configured = Some(resolved);
        OsdConfigureAction::Draw
    }

    /// The size a hide commit may unmap at, if any. A surface that was never
    /// shown still holds the compositor default (0,0) against the pill's
    /// bottom-only anchor; committing that is the protocol error that killed
    /// the live client while the brightness OSD expired in framed mode.
    pub fn hide_commit(&self) -> Option<(u32, u32)> {
        let size = self.requested.or(self.configured)?;
        layer_request(Anchor::BOTTOM, size).map(|(_, size)| size)
    }

    /// The OSD was hidden: the surface unmaps and the ack is forgotten.
    pub fn hide(&mut self) {
        self.visible = false;
        self.configured = None;
        self.requested = None;
    }
}

/// One passive overlay: the layer surface, its shm pool and the themed
/// painter. Created once at startup and kept for the process lifetime —
/// sctk offers no layer-surface destroy — shown and hidden on demand.
pub struct OsdOverlay {
    layer: Option<LayerSurface>,
    pool: Option<SlotPool>,
    /// Kept alive so the empty input region stays settable on every show
    /// (`Region` destroys the wl_region on drop; the surface state itself
    /// is re-asserted per show like the rest of the geometry).
    _input_region: Option<Region>,
    configure: OsdConfigure,
    view: OsdView,
    scale: u32,
    /// The frame waiting to be painted once the compositor configures.
    pending: Option<OsdKind>,
}

impl OsdOverlay {
    /// Adopts the shell-created surface and finishes its passive setup:
    /// bottom-center anchor with margin, no keyboard, no exclusive zone,
    /// an empty pointer input region, and the paint pool. The surface stays
    /// uncommitted — unmapped until the first [`show`](Self::show).
    pub fn new(
        compositor: &CompositorState,
        layer: LayerSurface,
        shm: &Shm,
        style: OsdStyle,
        scale: u32,
    ) -> Self {
        // One view (one text engine) backs both the pool sizing and every
        // frame; the pool holds exactly the double-buffered device bytes,
        // scale applied once through [`geometry`].
        let view = OsdView::new_with(style, scale as f32);
        let g = geometry(scale);
        let pool = SlotPool::new(g.pool_bytes, shm)
            .map_err(|err| eprintln!("oh-shell osd: cannot create pool: {err}"))
            .ok();
        // Fail closed: the empty input region is what keeps the compositor
        // from routing pointer events to the pill. Without it the surface
        // could swallow clicks over whatever it hovers — so if it cannot be
        // created, the overlay never adopts the surface and never maps.
        let region = match Region::new(compositor) {
            Ok(region) => region,
            Err(err) => {
                eprintln!(
                    "oh-shell osd: cannot create an empty input region ({err}); \
                     the overlay stays hidden"
                );
                return Self {
                    layer: None,
                    pool: None,
                    _input_region: None,
                    configure: OsdConfigure::new(g.logical),
                    view,
                    scale,
                    pending: None,
                };
            }
        };
        apply_passive_geometry(&layer);
        layer.wl_surface().set_input_region(Some(region.wl_region()));

        Self {
            layer: Some(layer),
            pool,
            _input_region: Some(region),
            configure: OsdConfigure::new(g.logical),
            view,
            scale,
            pending: None,
        }
    }

    /// Whether this overlay owns `layer` (configure/closed routing).
    pub fn owns(&self, layer: &LayerSurface) -> bool {
        self.layer.as_ref().is_some_and(|own| own == layer)
    }

    /// Swaps in a fresh style (live theme reload). The next frame uses it.
    pub fn restyle(&mut self, style: OsdStyle) {
        self.view = OsdView::new_with(style, self.scale as f32);
    }

    /// Shows `kind`: re-asserts the geometry (an unmap forgets it), then
    /// either draws immediately (still mapped, same logical size), lets an
    /// identical outstanding configure finish (no re-commit), or requests a
    /// fresh configure with a bufferless commit. `set_size` speaks LOGICAL
    /// units — the buffer stays device pixels behind the buffer scale.
    /// No-ops without a surface (compositor-gone or region fail-closed).
    pub fn show(&mut self, kind: OsdKind) {
        let Some(layer) = self.layer.as_ref() else {
            return;
        };
        let g = geometry(self.scale);
        self.pending = Some(kind);
        apply_passive_geometry(layer);
        if let Some(region) = self._input_region.as_ref() {
            layer.wl_surface().set_input_region(Some(region.wl_region()));
        }
        match self.configure.show(g.logical) {
            OsdConfigureAction::Draw => self.draw(),
            OsdConfigureAction::Reconfigure => {
                // The one rule: never commit a zero dimension without both
                // matching anchors (the pill is bottom-anchored, so its
                // size must be real).
                layer.set_size(g.logical.0, g.logical.1);
                commit_checked(layer, Anchor::BOTTOM, g.logical);
            }
            OsdConfigureAction::Ignore => {}
        }
    }

    /// Hides the OSD: unmaps the surface (null buffer) and forgets the
    /// configure state — the shown frame is discarded, not kept alive.
    pub fn hide(&mut self) {
        if let Some(layer) = self.layer.as_ref() {
            // Only a sized surface can be unmapped: a never-shown overlay
            // holds (0,0) against a bottom-only anchor, and committing that
            // is a protocol error (F16 live crash, framed-mode brightness).
            if let Some(size) = self.configure.hide_commit() {
                layer.wl_surface().attach(None, 0, 0);
                commit_checked(layer, Anchor::BOTTOM, size);
            }
        }
        self.pending = None;
        self.configure.hide();
    }

    /// Feeds one configure; paints the pending frame when it matches.
    pub fn configure(&mut self, size: (u32, u32)) {
        match self.configure.configure(size) {
            OsdConfigureAction::Draw => self.draw(),
            OsdConfigureAction::Reconfigure | OsdConfigureAction::Ignore => {}
        }
    }

    /// The compositor destroyed the surface (e.g. output removal): the
    /// overlay is dead — shows become no-ops until the shell recreates it.
    pub fn closed(&mut self) {
        self.layer = None;
        self.pool = None;
        self._input_region = None;
        self.pending = None;
        self.configure.hide();
    }

    /// Renders the pending frame into the pool and commits it.
    fn draw(&mut self) {
        let Some(kind) = self.pending.take() else { return };
        let Some(layer) = self.layer.as_ref() else { return };
        let Some(pool) = self.pool.as_mut() else { return };

        let scale = self.scale;
        let (width, height) = self.view.device_size();
        let stride = (width * 4) as i32;
        let (buffer, canvas) = match pool.create_buffer(
            width as i32,
            height as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(buffer) => buffer,
            Err(err) => {
                eprintln!("oh-shell osd: cannot create buffer: {err}");
                return;
            }
        };
        let pixmap = self.view.paint(kind);
        rgba_to_bgra(pixmap.data(), canvas);

        layer.wl_surface().set_buffer_scale(scale as i32);
        layer
            .wl_surface()
            .damage_buffer(0, 0, width as i32, height as i32);
        if let Err(err) = buffer.attach_to(layer.wl_surface()) {
            eprintln!("oh-shell osd: cannot attach buffer: {err}");
            return;
        }
        // The surface's logical size is the device canvas divided by the
        // buffer scale (a draw only runs on a matching configure).
        commit_checked(layer, Anchor::BOTTOM, (width / scale, height / scale));
    }
}

/// `tiny_skia` paints RGBA; shm `Argb8888` is BGRA in memory on
/// little-endian. Same conversion the bar and banner frames use (render.rs
/// is deliberately not linked here — the osd module stays standalone).
fn rgba_to_bgra(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

/// The one layer-surface commit rule (F16 live crash): a size with a zero
/// dimension is only ever committed with BOTH matching anchors, and a
/// surface that was never sized (the compositor default 0×0) is never
/// committed against a partial anchor set. Returns the request a commit may
/// carry, or `None` when the commit must be skipped entirely.
///
/// Standalone copy: the `osd` module compiles alone (the `osd_view`
/// harness includes it without the rest of the binary), so the rule is
/// duplicated here verbatim from `crate::desktop::window` — the tripwire
/// test pins the copies identical. The funnel below is the only commit
/// path this module may use.
fn layer_request(anchor: Anchor, size: (u32, u32)) -> Option<(Anchor, (u32, u32))> {
    let width_ok = size.0 > 0 || anchor.contains(Anchor::LEFT | Anchor::RIGHT);
    let height_ok = size.1 > 0 || anchor.contains(Anchor::TOP | Anchor::BOTTOM);
    (width_ok && height_ok).then_some((anchor, size))
}

/// The commit funnel (F17 L32): every layer-surface commit in this
/// module passes through here — the rule is checked against the size
/// the commit's pending state carries, and a violating commit is
/// refused (logged) instead of killing the event loop. The rule text
/// is inline and verbatim (the tripwire test pins it across every
/// funnel); [`layer_request`] stays the request-time validator.
fn commit_checked(layer: &LayerSurface, anchor: Anchor, size: (u32, u32)) -> bool {
    let width_ok = size.0 > 0 || anchor.contains(Anchor::LEFT | Anchor::RIGHT);
    let height_ok = size.1 > 0 || anchor.contains(Anchor::TOP | Anchor::BOTTOM);
    if !(width_ok && height_ok) {
        eprintln!(
            "oh-shell osd: refusing a layer-surface commit at {}x{} without both opposite anchors",
            size.0, size.1
        );
        return false;
    }
    layer.commit();
    true
}

/// The passive-HUD surface state, re-asserted on creation and on every
/// show (an unmap makes the compositor forget it). Bottom edge only: the
/// unanchored horizontal edges center the pill; it never reserves space,
/// never takes keyboard focus, and overlaps nothing exclusively. The
/// layer rides along (S22): smithay's unmap reset drops the pending
/// layer too, so a pill remapping without set_layer opens at the
/// Background default — under the windows instead of over them.
fn apply_passive_geometry(layer: &LayerSurface) {
    layer.set_layer(Layer::Overlay);
    layer.set_anchor(Anchor::BOTTOM);
    layer.set_margin(0, 0, OSD_BOTTOM_MARGIN, 0);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
}

/// The configure lifecycle's own tests: pure state, no Wayland objects, so
/// they run identically in the binary and in the `osd_view` harness.
#[cfg(test)]
mod lifecycle_tests {
    use super::OsdConfigure;

    fn show_configure_then_redraw() -> OsdConfigure {
        let mut lc = OsdConfigure::default();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.configure((168, 44)), super::OsdConfigureAction::Draw);
        lc
    }

    #[test]
    fn first_show_awaits_configure_then_draws() {
        let mut lc = OsdConfigure::default();
        // The surface has never committed: the first show must request a
        // configure (bufferless commit) instead of attaching a buffer no
        // ack covers.
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        // Only the matching configure draws.
        assert_eq!(lc.configure((168, 44)), super::OsdConfigureAction::Draw);
    }

    #[test]
    fn configure_without_a_show_is_ignored() {
        let mut lc = OsdConfigure::default();
        assert_eq!(lc.configure((168, 44)), super::OsdConfigureAction::Ignore);
    }

    #[test]
    fn same_size_show_while_visible_draws_immediately() {
        let mut lc = show_configure_then_redraw();
        // Still mapped, same size: no configure roundtrip, draw right away.
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Draw);
    }

    #[test]
    fn changed_size_show_reconfigures() {
        let mut lc = show_configure_then_redraw();
        assert_eq!(lc.show((336, 88)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.configure((336, 88)), super::OsdConfigureAction::Draw);
    }

    #[test]
    fn superseded_configure_lands_and_the_newest_frame_wins() {
        let mut lc = OsdConfigure::default();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.show((336, 88)), super::OsdConfigureAction::Reconfigure);
        // R3-1: refusing a superseded configure leaves its request
        // outstanding and starves every later show — it lands instead, and
        // draw() consumes the NEWEST pending frame.
        assert_eq!(lc.configure((168, 44)), super::OsdConfigureAction::Draw);
        assert_eq!(lc.configure((336, 88)), super::OsdConfigureAction::Draw);
    }

    #[test]
    fn unspecified_configure_dimensions_resolve_against_the_request() {
        let mut lc = OsdConfigure::default();
        // A zero dimension lets the client pick: resolve it against the
        // outstanding request and draw.
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.configure((0, 44)), super::OsdConfigureAction::Draw, "zero width");
        lc.hide();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.configure((168, 0)), super::OsdConfigureAction::Draw, "zero height");
        lc.hide();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.configure((0, 0)), super::OsdConfigureAction::Draw, "fully unspecified");
    }

    #[test]
    fn nonzero_hint_lands_and_the_next_show_draws_at_fixed_geometry() {
        let mut lc = OsdConfigure::default();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        // A legitimate compositor hint (nonzero, different from the
        // request) lands — but layer-shell sizes are hints and this
        // fixed-size client chooses its own geometry.
        assert_eq!(lc.configure((170, 46)), super::OsdConfigureAction::Draw);
        // The next show must DRAW at the fixed requested geometry at once:
        // the hint is not owed another configure, and waiting for one would
        // hang a mapped surface (R3-1's starvation, second form).
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Draw);
    }

    #[test]
    fn hide_discards_and_stale_configures_draw_nothing() {
        let mut lc = show_configure_then_redraw();
        lc.hide();
        // A configure for the hidden surface is stale: nothing to draw.
        assert_eq!(lc.configure((168, 44)), super::OsdConfigureAction::Ignore);
    }

    #[test]
    fn show_after_hide_reconfigures_before_drawing() {
        let mut lc = show_configure_then_redraw();
        lc.hide();
        // The unmap made the compositor forget the ack: reconfigure first.
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.configure((168, 44)), super::OsdConfigureAction::Draw);
    }

    #[test]
    fn show_while_same_size_configure_is_outstanding_does_not_recommit() {
        let mut lc = OsdConfigure::default();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        // Frequent updates (volume slider, repeated keys) while the first
        // configure is still outstanding must not spam bufferless commits:
        // the request is already in flight and the newest pending frame
        // paints when the configure lands.
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Ignore);
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Ignore);
        assert_eq!(lc.configure((168, 44)), super::OsdConfigureAction::Draw);
        // The request survives the suppression: exactly one configure draws.
    }

    #[test]
    fn show_with_a_different_size_while_outstanding_recommits() {
        let mut lc = OsdConfigure::default();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        // A changed size must supersede the outstanding request.
        assert_eq!(lc.show((336, 88)), super::OsdConfigureAction::Reconfigure);
        assert_eq!(lc.configure((336, 88)), super::OsdConfigureAction::Draw);
    }

    #[test]
    fn hiding_a_never_shown_overlay_commits_nothing() {
        // F16 live crash: framed mode never shows the pill, but the
        // brightness window still expires and hides it. The surface holds
        // the compositor default (0,0) against a bottom-only anchor, and
        // committing that is a protocol error that kills the client.
        let lc = OsdConfigure::default();
        assert_eq!(lc.hide_commit(), None);
    }

    #[test]
    fn hiding_a_shown_overlay_unmaps_at_its_size_once() {
        let mut lc = show_configure_then_redraw();
        assert_eq!(lc.hide_commit(), Some((168, 44)));
        lc.hide();
        assert_eq!(lc.hide_commit(), None, "a second hide commits nothing");
    }

    #[test]
    fn hiding_while_a_configure_is_outstanding_uses_the_request() {
        let mut lc = OsdConfigure::default();
        assert_eq!(lc.show((168, 44)), super::OsdConfigureAction::Reconfigure);
        // The size was already sent; unmapping at it is valid.
        assert_eq!(lc.hide_commit(), Some((168, 44)));
    }

    #[test]
    fn a_zero_dimension_commits_only_with_both_matching_anchors() {
        use smithay_client_toolkit::shell::wlr_layer::Anchor;
        // The rule's single home is crate::desktop::window; these pins
        // keep the OSD's own expectations honest against it.
        assert_eq!(super::layer_request(Anchor::BOTTOM, (0, 0)), None);
        assert_eq!(super::layer_request(Anchor::BOTTOM, (168, 44)), Some((Anchor::BOTTOM, (168, 44))));
        assert_eq!(super::layer_request(Anchor::TOP | Anchor::RIGHT, (0, 44)), None);
        assert_eq!(
            super::layer_request(Anchor::LEFT | Anchor::RIGHT, (0, 44)),
            Some((Anchor::LEFT | Anchor::RIGHT, (0, 44))),
            "a zero width is legal with both horizontal anchors"
        );
        assert_eq!(
            super::layer_request(Anchor::TOP | Anchor::BOTTOM, (168, 0)),
            Some((Anchor::TOP | Anchor::BOTTOM, (168, 0))),
            "a zero height is legal with both vertical anchors"
        );
        assert_eq!(
            super::layer_request(Anchor::all(), (0, 0)),
            Some((Anchor::all(), (0, 0))),
            "the fill idiom: every zero axis is anchored"
        );
    }
}

/// The 2x regression the review flagged: `set_buffer_scale` means layer
/// sizes are LOGICAL surface units (what `set_size` sends and what the
/// compositor configures back), while buffers stay device pixels (logical
/// × scale). One pure policy pins both, so the overlay can never again
/// send device pixels as logical size or double-apply the scale to the
/// pool. No Wayland objects needed — runs in the binary and in the
/// `osd_view` harness alike.
#[cfg(test)]
mod geometry_tests {
    use super::{geometry, OsdStyle, OsdView};

    #[test]
    fn scale_1_is_logical_surface_and_equal_device_buffer() {
        let g = geometry(1);
        assert_eq!(g.logical, (168, 44));
        assert_eq!(g.device, (168, 44));
        assert_eq!(g.pool_bytes, 168 * 44 * 4 * 2);
    }

    #[test]
    fn scale_2_doubles_the_buffer_not_the_surface() {
        let g = geometry(2);
        assert_eq!(g.logical, (168, 44), "layer size stays logical at 2x");
        assert_eq!(g.device, (336, 88), "buffer is device pixels at 2x");
        assert_eq!(g.pool_bytes, 336 * 88 * 4 * 2, "pool holds device bytes, scale applied once");
    }

    #[test]
    fn geometry_agrees_with_the_view_and_the_paint_size() {
        for scale in [1u32, 2, 3] {
            let g = geometry(scale);
            let view = OsdView::new_with(OsdStyle::default(), scale as f32);
            assert_eq!(g.logical, (super::super::view::OSD_WIDTH as u32, super::super::view::OSD_HEIGHT as u32));
            assert_eq!(g.device, view.device_size(), "draw buffer matches the policy");
        }
    }
}
