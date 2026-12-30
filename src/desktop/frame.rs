//! F15 T2: frame geometry, edge reservations and thin-strip rendering.
//!
//! The Caelestia-style framed desktop drawn as four tight edge surfaces
//! instead of one full-screen canvas: a full-height rail on the left, and
//! top/right/bottom strips a few pixels deep. Each buffer is sized to its
//! painted content — paper, the concave corners where the wallpaper's
//! rounded corners meet the frame, the stacked ink shadow that falls into
//! the wallpaper, and any drawer growing out of that edge (its buffer
//! extends edge-locally only while the drawer is open). Pixels beyond the
//! paper stay transparent while the desktop idles; while a drawer shows
//! they carry the drawer scrim (T5 S3) — the reference's dimmed desktop,
//! laid first so the shadow rings and the lit drawer bodies stack over
//! it, and committed strictly inside the planned spans (the wallpaper
//! interior between the strips belongs to no surface and is never
//! touched). Scrimmed pixels are never part of the input regions, so
//! they never intercept the pointer.
//!
//! Geometry is a direct restatement of the reference measurements: rail 60,
//! frame 6, screen radius 12, drawer radius 25, shadow rings reaching
//! 1.25–9 px into the wallpaper with alphas 16/12/9/6 over ink `#2b1a16`.
//! Animated drawer spans are canonicalized to whole physical pixels before
//! any path is generated, so rasterization (which clips edges against each
//! surface's bounds) cannot drift between the strips and the monolithic
//! frame. The four buffer rects partition the painted frame, so
//! compositing the strips equals painting one surface within the planned
//! buffers (tested byte-exact; the scrim plays by the same rule).
//! Everything else takes its thicknesses from [`DesktopConfig`] and its
//! paper color as a parameter — palette-independent, like the rest of
//! `desktop`.
//!
//! Idle allocations stay thin (73×1080, 1848×19, 16×1042, 1848×19 on a
//! 1080p preset screen — under 8% of the pixels); no full-screen pixmap is
//! ever allocated by this module. T4 maps each [`StripPlan`] to a layer
//! surface: [`FrameGeometry::reservations`] gives the exclusive-zone
//! widths, [`FrameGeometry::plan`] gives buffer rects and input regions,
//! [`paint_strip`] renders. Drawers animate by writing a [`Span`] and
//! re-planning.
#![allow(dead_code)] // consumed by tests now and the T4 Wayland mapping next

use crate::desktop::DesktopConfig;
use crate::theme::Rgba;
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Shader, Transform};

/// Deepest shadow ring reach into the wallpaper (reference `shape.rs`).
pub const SHADOW_REACH: f32 = 9.0;
/// Stacked ink shadow rings: (reach into the wallpaper, alpha).
const SHADOW_RINGS: [(f32, u8); 4] = [(9.0, 6), (5.5, 9), (3.0, 12), (1.25, 16)];
/// The ink shadow tone the rings stack into (reference `shape.rs::paint`).
const SHADOW_INK: (u8, u8, u8) = (0x2b, 0x1a, 0x16);

/// The scrim pulled over the wallpaper while a drawer shows (the
/// reference's dimmed desktop): the frame's own ink tone at 40%. The
/// pinned reference ships no scrim token, so the tone stays the one the
/// frame already casts its shadows with — one ink everywhere — and 40%
/// keeps the wallpaper readable under the drawer's lit body. Layered
/// first: the shadow rings and the bodies stack over it.
const DIM_ALPHA: u8 = 102;

/// A drawer span on one edge: `from..to` along the edge, `depth` inward
/// from the screen edge, notch corners rounded with `radius` (0 falls back
/// to the profile's drawer radius). A span stays inert until its depth
/// passes the edge thickness (reference thresholds).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub from: f32,
    pub to: f32,
    pub depth: f32,
    pub radius: f32,
}

impl Span {
    /// No drawer.
    pub const CLOSED: Span = Span { from: 0.0, to: 0.0, depth: 0.0, radius: 0.0 };

    /// The bounding box of two spans (S27): what a strip buffer must
    /// cover to paint either span. A `CLOSED` partner yields the other;
    /// two open spans union `from..to` along the edge, take the deeper
    /// wall, keep the wider radius.
    pub fn union(a: Span, b: Span) -> Span {
        if a == Self::CLOSED {
            return b;
        }
        if b == Self::CLOSED {
            return a;
        }
        Span {
            from: a.from.min(b.from),
            to: a.to.max(b.to),
            depth: a.depth.max(b.depth),
            radius: a.radius.max(b.radius),
        }
    }
}

impl Default for Span {
    fn default() -> Self {
        Self::CLOSED
    }
}

/// Screen edge selector (buffer and reservation sides).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Top,
    Right,
    Bottom,
}

/// An integer pixel rectangle in screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// One edge surface plan: the tight buffer rect (transparent inward
/// margins included) and input rects clipped to that buffer (screen
/// coordinates; T4 converts to surface-local by the buffer origin).
#[derive(Clone, Debug, PartialEq)]
pub struct StripPlan {
    pub edge: Edge,
    pub buffer: PixelRect,
    pub input: Vec<PixelRect>,
}

/// The four strip surfaces T4 maps and routes.
#[derive(Clone, Debug, PartialEq)]
pub struct FramePlan {
    pub left: StripPlan,
    pub top: StripPlan,
    pub right: StripPlan,
    pub bottom: StripPlan,
}

/// Pure frame geometry: screen size, thicknesses, radii and drawer spans.
#[derive(Clone)]
pub struct FrameGeometry {
    pub width: f32,
    pub height: f32,
    /// Left rail thickness (reference 60).
    pub rail: f32,
    /// Frame thickness around the other three edges (reference 6).
    pub border: f32,
    /// The wallpaper window's corner radius (reference 12).
    pub screen_radius: f32,
    /// Drawer corners and concave fillets (reference 25).
    pub drawer_radius: f32,
    pub left: Span,
    pub top: Span,
    pub right: Span,
    pub bottom: Span,
    /// The notification corner pinned to the top-right (T5): `from..to`
    /// along the top edge, `depth` down its right edge. When it shows it
    /// replaces the screen's top-right corner in the hole and widens the
    /// right strip.
    pub corner: Span,
    /// The OSD panel (F16 S7): `from..to` down the right edge, `depth`
    /// inward — the session's smaller neighbor on the same edge, never
    /// shown beside it (the geometry carries whichever box is live).
    pub osd: Span,
    /// F16 T3 (S1): the rail popout — `from..to` down the LEFT edge,
    /// `depth` inward from the screen's left edge: the controls drawer's
    /// smaller neighbor, never shown beside it (the geometry carries
    /// whichever box is live).
    pub popout: Span,
    /// How far the drawer scrim is pulled over the wallpaper, `0.0..=1.0`
    /// (F16 S4): the reference dims ONLY while the session drawer is
    /// open (`ContentWindow.qml`'s `screenState.session && enabled`
    /// scrim — never on hover), and its opacity fades with that drawer.
    /// Every hover-opened drawer leaves this at 0: no scrim at all.
    pub scrim: f32,
}

impl FrameGeometry {
    /// Geometry for an enabled profile; `None` keeps the desktop off — the
    /// opt-in gate T4 checks before creating any surface.
    pub fn from_config(config: &DesktopConfig, width: u32, height: u32) -> Option<Self> {
        if !config.enabled {
            return None;
        }
        let (w, h) = (width.max(1) as f32, height.max(1) as f32);
        let border = config.frame.border as f32;
        Some(Self {
            width: w,
            height: h,
            rail: (config.rail.width as f32).min(w - border).max(0.0),
            border,
            screen_radius: config.frame.screen_radius as f32,
            drawer_radius: config.frame.drawer_radius as f32,
            left: Span::CLOSED,
            top: Span::CLOSED,
            right: Span::CLOSED,
            bottom: Span::CLOSED,
            corner: Span::CLOSED,
            osd: Span::CLOSED,
            popout: Span::CLOSED,
            scrim: 0.0,
        })
    }

    /// Wayland exclusive-zone widths: the rail takes the left edge at full
    /// height, the frame borders the other three (preset: 60/6/6/6).
    pub fn reservations(&self) -> [(Edge, u32); 4] {
        [
            (Edge::Left, self.rail as u32),
            (Edge::Top, self.border as u32),
            (Edge::Right, self.border as u32),
            (Edge::Bottom, self.border as u32),
        ]
    }

    /// The span as actually drawn: canonicalized to whole physical pixels,
    /// then clamped into the edge's straight run and the depth ceiling;
    /// `None` when inert (reference thresholds: a span only opens once its
    /// canonical depth passes the edge thickness by half a pixel).
    fn drawn(&self, span: Span, run: (f32, f32), depth_max: f32, thickness: f32) -> Option<Span> {
        // Rounding before any geometry is generated is what keeps the four
        // strips composable: integer vertices give every fillet arc an
        // integer bounding box that sits at least a pixel inside its strip
        // buffer, so rasterization never clips an edge mid-curve and each
        // strip's pixels match the monolithic painting byte for byte.
        let depth = span.depth.round();
        if depth <= thickness + 0.5 {
            return None;
        }
        let from = span.from.round().max(run.0);
        let to = span.to.round().min(run.1);
        if to <= from {
            return None;
        }
        Some(Span { from, to, depth: depth.min(depth_max), radius: span.radius.round() })
    }

    /// The wallpaper outline the frame leaves open, clockwise from its
    /// top-left corner, as `(x, y, corner radius)`: screen corners take the
    /// screen radius, every notch corner takes its drawer's radius — the
    /// concave fillets where a drawer joins the edge.
    pub fn hole(&self) -> Vec<(f32, f32, f32)> {
        let (w, h) = (self.width, self.height);
        let (l, t, r, b) = (self.rail, self.border, w - self.border, h - self.border);
        let (r_scr, r_dr) = (self.screen_radius, self.drawer_radius);
        let mut p = Vec::with_capacity(20);
        push_corner(&mut p, l, t, r_scr);
        if let Some(s) = self.drawn(self.top, (l, r), b, self.border) {
            push_notch(&mut p, s.from, t, s.from, s.depth, s.to, s.depth, s.to, t, radius_of(s, r_dr));
        }
        // The notification corner (reference `Frame::corner`): when it
        // shows it carves the wallpaper's top-right bite out of the hole
        // — off the top edge at the box's left edge, down to its depth,
        // east to the wallpaper edge — so the box interior paints as the
        // drawer's paper backdrop exactly like every notch, while the
        // thin bands above and beside it stay frame. The trace never runs
        // along the screen edges: an edge collinear with the fill region's
        // own boundary corrupts the EvenOdd winding. The screen corner is
        // replaced: the bite consumes it.
        if let Some(c) = self.drawn(self.corner, (l, r), h - self.border, self.border) {
            let cr = radius_of(c, r_dr);
            push_corner(&mut p, c.from, t, cr);
            push_corner(&mut p, c.from, c.depth, cr);
            push_corner(&mut p, r, c.depth, cr);
        } else {
            push_corner(&mut p, r, t, r_scr);
        }
        if let Some(s) = self.drawn(self.right, (t, b), w - self.rail, self.border) {
            push_notch(&mut p, r, s.from, w - s.depth, s.from, w - s.depth, s.to, r, s.to, radius_of(s, r_dr));
        } else if let Some(s) = self.drawn(self.osd, (t, b), w - self.rail, self.border) {
            // F16 S7: the OSD panel carves the right edge's notch when
            // the session does not — the two boxes share the edge and
            // never show together, so one notch position serves both.
            push_notch(&mut p, r, s.from, w - s.depth, s.from, w - s.depth, s.to, r, s.to, radius_of(s, r_dr));
        }
        push_corner(&mut p, r, b, r_scr);
        if let Some(s) = self.drawn(self.bottom, (l, r), b, self.border) {
            push_notch(&mut p, s.to, b, s.to, h - s.depth, s.from, h - s.depth, s.from, b, radius_of(s, r_dr));
        }
        push_corner(&mut p, l, b, r_scr);
        if let Some(s) = self.drawn(self.left, (t, b), w - self.border, self.rail) {
            push_notch(&mut p, l, s.to, s.depth, s.to, s.depth, s.from, l, s.from, radius_of(s, r_dr));
        } else if let Some(s) = self.drawn(self.popout, (t, b), w - self.border, self.rail) {
            // F16 T3: the popout carves the left edge's notch when the
            // controls drawer does not — the two boxes share the edge
            // and never show together, so one notch position serves both
            // (the session/osd rule).
            push_notch(&mut p, l, s.to, s.depth, s.to, s.depth, s.from, l, s.from, radius_of(s, r_dr));
        }
        p
    }

    /// Tight per-edge buffer plans. The buffer rects partition the painted
    /// frame exactly once per pixel: the rail claims the left column at full
    /// height (idle width `rail + screen_radius + 1` — paper, corner curves
    /// and shadow), the top/bottom strips span the rest at `border + max
    /// (screen_radius, shadow) + 1` deep (curved inside corners included),
    /// and the right strip takes the middle band. An open drawer widens or
    /// deepens its own edge's buffer, and fillet arcs of neighboring
    /// drawers may nudge a shared seam outward when a cut would drift.
    pub fn plan(&self) -> FramePlan {
        let (w, h) = (self.width, self.height);
        let s = SHADOW_REACH;
        let (left, top, right, bottom, corner) = (
            self.drawn(self.left, (self.border, h - self.border), w - self.border, self.rail),
            self.drawn(self.top, (self.rail, w - self.border), h - self.border, self.border),
            self.drawn(self.right, (self.border, h - self.border), w - self.rail, self.border),
            self.drawn(self.bottom, (self.rail, w - self.border), h - self.border, self.border),
            self.drawn(self.corner, (self.rail, w - self.border), h - self.border, self.border),
        );
        let osd = self.drawn(self.osd, (self.border, h - self.border), w - self.rail, self.border);
        let popout = self.drawn(self.popout, (self.border, h - self.border), w - self.border, self.rail);
        let band_h = self.border + self.screen_radius.max(s) + 1.0;
        // The corner grows out of the TOP edge: its carved body paints in
        // the top strip, so that strip deepens over the body (+ shadow
        // reach; the seam dodge adds headroom for the fillet arcs). The
        // thin band beside the body stays on the idle right strip.
        let right_w = (self.border + s + 1.0)
            .max(right.map_or(0.0, |d| d.depth + s + 1.0))
            .max(osd.map_or(0.0, |d| d.depth + s + 1.0))
            .min(w);
        let left_w = (self.rail + self.screen_radius + 1.0)
            .max(left.map_or(0.0, |d| d.depth + s + 1.0))
            .max(popout.map_or(0.0, |d| d.depth + s + 1.0))
            .min((w - right_w).max(0.0));
        let bottom_h = band_h.max(bottom.map_or(0.0, |d| d.depth + s + 1.0)).min(h);
        let top_h = band_h
            .max(top.map_or(0.0, |d| d.depth + s + 1.0))
            .max(corner.map_or(0.0, |c| c.depth + s + 1.0))
            .min((h - bottom_h).max(0.0));

        // Quantize shared boundaries toward the hugging paint. Every fillet
        // arc then gets a vote: the rasterizer clips path edges against each
        // surface's bounds, and a cubic that crosses a seam restarts its
        // fixed-point stepping at the cut with re-rounded endpoints, so the
        // strips would drift from the monolithic painting. Straight walls
        // stay row-exact when clipped, so only arc boxes are dodged — each
        // scan walks its seam to the nearest position with a pixel of
        // clearance, growing only the strip that owns the seam.
        let boxes = arc_boxes(self);
        let ideal_left = left_w.ceil() as i32;
        let ideal_right = (w - right_w).floor() as i32;
        let ideal_top = top_h.ceil() as i32;
        let ideal_bot = (h - bottom_h).floor() as i32;
        let cuts_x = |b: &(i32, i32, i32, i32), x: i32, y0: i32, y1: i32| {
            b.0 <= x && x <= b.1 && b.2 < y1 && y0 < b.3
        };
        let cuts_y = |b: &(i32, i32, i32, i32), y: i32, x0: i32, x1: i32| {
            b.2 <= y && y <= b.3 && b.0 < x1 && x0 < b.1
        };
        let mut left_x = ideal_left;
        while left_x < ideal_right && boxes.iter().any(|b| cuts_x(b, left_x, 0, h as i32)) {
            left_x += 1;
        }
        let mut bot_y = ideal_bot;
        while bot_y > ideal_top && boxes.iter().any(|b| cuts_y(b, bot_y, left_x, w as i32)) {
            bot_y -= 1;
        }
        let mut top_y = ideal_top;
        while top_y < bot_y && boxes.iter().any(|b| cuts_y(b, top_y, left_x, w as i32)) {
            top_y += 1;
        }
        let mut right_x = ideal_right;
        while right_x > left_x && boxes.iter().any(|b| cuts_x(b, right_x, top_y, bot_y)) {
            right_x -= 1;
        }
        let (left_x, top_y) = (left_x.min(right_x), top_y.min(bot_y));
        let left_b = px_rect(0.0, 0.0, left_x as f32, h);
        let top_b = px_rect(left_x as f32, 0.0, w - left_x as f32, top_y as f32);
        let right_b = px_rect(right_x as f32, top_y as f32, w - right_x as f32, (bot_y - top_y) as f32);
        let bottom_b = px_rect(left_x as f32, bot_y as f32, w - left_x as f32, h - bot_y as f32);
        // Interactive candidates: bands plus drawers minus rounded corners.
        let mut candidates: Vec<PixelRect> = Vec::with_capacity(12);
        push_rect(&mut candidates, 0.0, 0.0, self.rail, h);
        push_rect(&mut candidates, 0.0, 0.0, w, self.border);
        push_rect(&mut candidates, w - self.border, 0.0, self.border, h);
        push_rect(&mut candidates, 0.0, h - self.border, w, self.border);
        for (edge, d) in [
            (Edge::Left, left),
            (Edge::Top, top),
            (Edge::Right, right),
            (Edge::Bottom, bottom),
            // The corner box interacts like a top drawer hugging the
            // right edge: rounded inward corners, band sliver included.
            (Edge::Top, corner),
            // The OSD panel interacts like a right drawer — it IS the
            // right drawer whenever the session is not.
            (Edge::Right, osd),
            // The popout interacts like a left drawer — it IS the left
            // drawer whenever the controls page is not (F16 T3).
            (Edge::Left, popout),
        ] {
            if let Some(d) = d {
                self.push_drawer_rects(&mut candidates, edge, d);
            }
        }
        // Per-strip input: candidates clipped to the painting buffer.
        let input = |owner: PixelRect| {
            let mut out = Vec::new();
            for c in &candidates {
                let (x0, y0) = (c.x.max(owner.x), c.y.max(owner.y));
                let x1 = (c.x + c.width as i32).min(owner.x + owner.width as i32);
                let y1 = (c.y + c.height as i32).min(owner.y + owner.height as i32);
                let r = PixelRect { x: x0, y: y0, width: (x1 - x0) as u32, height: (y1 - y0) as u32 };
                if x1 > x0 && y1 > y0 && !out.contains(&r) {
                    out.push(r);
                }
            }
            out
        };
        FramePlan {
            left: StripPlan { edge: Edge::Left, buffer: left_b, input: input(left_b) },
            top: StripPlan { edge: Edge::Top, buffer: top_b, input: input(top_b) },
            right: StripPlan { edge: Edge::Right, buffer: right_b, input: input(right_b) },
            bottom: StripPlan { edge: Edge::Bottom, buffer: bottom_b, input: input(bottom_b) },
        }
    }

    /// Pushes a drawer's interactive rects: the box minus its two rounded
    /// inward corners (edge-side fillets stay outside the box, no cutout).
    fn push_drawer_rects(&self, rects: &mut Vec<PixelRect>, edge: Edge, d: Span) {
        let r = radius_of(d, self.drawer_radius).min((d.to - d.from).min(d.depth) * 0.5);
        let len = d.to - d.from;
        let (x, y) = match edge {
            Edge::Top => (d.from, 0.0),
            Edge::Bottom => (d.from, self.height - d.depth),
            Edge::Left => (0.0, d.from),
            Edge::Right => (self.width - d.depth, d.from),
        };
        let (bw, bh) = if matches!(edge, Edge::Top | Edge::Bottom) { (len, d.depth) } else { (d.depth, len) };
        let (body, caps) = if matches!(edge, Edge::Top | Edge::Bottom) {
            let (body_y, caps_y) = if edge == Edge::Bottom { (y + r, y) } else { (y, y + bh - r) };
            (px_rect(x, body_y, bw, bh - r), px_rect(x + r, caps_y, bw - 2.0 * r, r))
        } else {
            let (body_x, caps_x) = if edge == Edge::Right { (x + r, x) } else { (x, x + bw - r) };
            (px_rect(body_x, y, bw - r, bh), px_rect(caps_x, y + r, r, bh - 2.0 * r))
        };
        rects.extend([body, caps].iter().filter(|q| !q.is_empty()).copied());
    }
}

fn radius_of(span: Span, fallback: f32) -> f32 {
    if span.radius > 0.0 {
        span.radius
    } else {
        fallback
    }
}

/// Appends a screen corner, collapsing near-duplicates left by clamped
/// notches (reference dedup).
fn push_corner(pts: &mut Vec<(f32, f32, f32)>, x: f32, y: f32, radius: f32) {
    if pts.last().map_or(true, |q| (q.0 - x).abs() > 0.01 || (q.1 - y).abs() > 0.01) {
        pts.push((x, y, radius));
    }
}

/// Appends the four corners of one drawer notch.
#[allow(clippy::too_many_arguments)]
fn push_notch(
    pts: &mut Vec<(f32, f32, f32)>,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    x3: f32,
    y3: f32,
    x4: f32,
    y4: f32,
    radius: f32,
) {
    push_corner(pts, x1, y1, radius);
    push_corner(pts, x2, y2, radius);
    push_corner(pts, x3, y3, radius);
    push_corner(pts, x4, y4, radius);
}

fn px_rect(x: f32, y: f32, w: f32, h: f32) -> PixelRect {
    PixelRect {
        x: x.max(0.0) as i32,
        y: y.max(0.0) as i32,
        width: w.max(0.0) as u32,
        height: h.max(0.0) as u32,
    }
}

fn push_rect(rects: &mut Vec<PixelRect>, x: f32, y: f32, w: f32, h: f32) {
    if w > 0.5 && h > 0.5 {
        rects.push(px_rect(x, y, w, h));
    }
}

/// Paints one planned strip into `pixmap` (allocated at `strip.buffer`'s
/// size): the stacked ink shadow along the wallpaper edge, then the opaque
/// paper between the screen edge and the hole. Transparent margins stay
/// untouched. Returns `false` when the pixmap does not match the plan.
pub fn paint_strip(
    pixmap: &mut Pixmap,
    geometry: &FrameGeometry,
    strip: &StripPlan,
    surface: Rgba,
) -> bool {
    if pixmap.width() != strip.buffer.width || pixmap.height() != strip.buffer.height {
        return false;
    }
    paint_region(pixmap, geometry, strip.buffer, surface)
}

/// Fills the frame clipped to `region`: each shadow ring, then the paper,
/// is `region ∖ outline` with the outline inset `reach` into the hole
/// (EvenOdd). The hole is translated into layer-local coordinates while
/// the region rect stays at the layer origin, so a strip's pixels come out
/// identical to the same region of one full-screen painting.
fn paint_region(pixmap: &mut Pixmap, geometry: &FrameGeometry, region: PixelRect, surface: Rgba) -> bool {
    if region.is_empty() {
        return false;
    }
    let (ox, oy) = (-(region.x as f32), -(region.y as f32));
    let hole: Vec<(f32, f32, f32)> = geometry
        .hole()
        .into_iter()
        .map(|(x, y, r)| (x + ox, y + oy, r))
        .collect();
    let (bw, bh) = (region.width as f32, region.height as f32);
    // The scrim first, over the wallpaper the strips own — the drawer
    // bodies (carved bites) sit outside this path and stay lit. The
    // pixmap clips the fill to the region, so a strip's scrimmed pixels
    // match the same region of one full-screen painting byte for byte.
    // F16 S4: the reference dims ONLY while the session drawer is open
    // (ContentWindow.qml's session scrim — never on hover); the wiring
    // expresses that as `scrim`, the session's eased depth fraction.
    let scrim_alpha = ((DIM_ALPHA as f32 * geometry.scrim.clamp(0.0, 1.0)).round() as u8)
        .min(DIM_ALPHA);
    if scrim_alpha > 0 {
        if let Some(dim) = hole_path(&hole) {
            pixmap.fill_path(&dim, &solid(SHADOW_INK, scrim_alpha), FillRule::EvenOdd, Transform::identity(), None);
        }
    }
    for (reach, alpha) in SHADOW_RINGS {
        if let Some(ring) = region_minus_outline(&hole, reach, bw, bh) {
            pixmap.fill_path(&ring, &solid(SHADOW_INK, alpha), FillRule::EvenOdd, Transform::identity(), None);
        }
    }
    let Some(paper) = region_minus_outline(&hole, 0.0, bw, bh) else {
        return false;
    };
    pixmap.fill_path(&paper, &solid((surface.r, surface.g, surface.b), 255), FillRule::EvenOdd, Transform::identity(), None);
    true
}

/// The bare hole outline as one closed path (layer-local coordinates):
/// the scrim's fill region — the wallpaper minus every drawer body.
fn hole_path(hole: &[(f32, f32, f32)]) -> Option<tiny_skia::Path> {
    if hole.len() < 3 {
        return None;
    }
    let mut pb = PathBuilder::new();
    add_outline(&mut pb, hole);
    pb.finish()
}

/// `rect(0, 0, w, h) ∖ hole(inset)` as one EvenOdd path, layer-local
/// coordinates (the pixmap clips the fill to the region).
fn region_minus_outline(
    hole: &[(f32, f32, f32)],
    inset: f32,
    w: f32,
    h: f32,
) -> Option<tiny_skia::Path> {
    let pts = inset_corners(hole, inset);
    if pts.len() < 3 {
        return None;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(0.0, 0.0);
    pb.line_to(w, 0.0);
    pb.line_to(w, h);
    pb.line_to(0.0, h);
    pb.close();
    add_outline(&mut pb, &pts);
    pb.finish()
}

/// Each hole corner pushed `inset` into the hole along its edges' inward
/// normals, its radius shrinking on corners the hole bulges out of and
/// growing where it wraps around a notch — concentric arcs either way
/// (reference `shape.rs::trace`). Near-duplicates collapse.
fn inset_corners(hole: &[(f32, f32, f32)], inset: f32) -> Vec<(f32, f32, f32)> {
    let n = hole.len();
    if n < 3 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let prev = hole[(i + n - 1) % n];
        let (vx, vy, base) = hole[i];
        let next = hole[(i + 1) % n];
        let (Some((dinx, diny)), Some((doutx, douty))) =
            (unit(vx - prev.0, vy - prev.1), unit(next.0 - vx, next.1 - vy))
        else {
            continue;
        };
        let turn = dinx * douty - diny * doutx;
        let radius = (if turn > 0.0 { base - inset } else { base + inset }).max(0.0);
        let q = (vx + inset * (-diny - douty), vy + inset * (dinx + doutx), radius);
        if out.last().map_or(true, |p: &(f32, f32, f32)| {
            (p.0 - q.0).abs() > 0.01 || (p.1 - q.1).abs() > 0.01
        }) {
            out.push(q);
        }
    }
    out
}

/// Bounding boxes of every fillet arc the painting generates — the base
/// outline plus each shadow ring's inset outline, one `(x0, x1, y0, y1)`
/// per corner. A strip seam must not cut one of these boxes: straight
/// edges keep row-exact crossings when clipped, but a clipped cubic
/// restarts its stepping at the cut with re-rounded endpoints and drifts
/// from the monolithic painting.
fn arc_boxes(g: &FrameGeometry) -> Vec<(i32, i32, i32, i32)> {
    let hole = g.hole();
    let mut boxes = Vec::with_capacity(5 * hole.len());
    let mut push_outline = |pts: &[(f32, f32, f32)]| {
        let n = pts.len();
        for i in 0..n {
            let prev = pts[(i + n - 1) % n];
            let (vx, vy, _) = pts[i];
            let next = pts[(i + 1) % n];
            let Some(arc) = corner_arc(prev, pts[i], next) else { continue };
            boxes.push((
                arc.ax.min(arc.bx).min(vx).floor() as i32,
                arc.ax.max(arc.bx).max(vx).ceil() as i32,
                arc.ay.min(arc.by).min(vy).floor() as i32,
                arc.ay.max(arc.by).max(vy).ceil() as i32,
            ));
        }
    };
    push_outline(&hole);
    for (reach, _) in SHADOW_RINGS {
        push_outline(&inset_corners(&hole, reach));
    }
    boxes
}

/// One corner's fillet arc: the edge directions, the sweep angle, the arc
/// radius and its tangent points — exactly what [`add_outline`] renders.
struct CornerArc {
    dinx: f32,
    diny: f32,
    doutx: f32,
    douty: f32,
    turn: f32,
    radius: f32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
}

/// Builds [`CornerArc`] for one polygon corner, or `None` when the corner
/// sharpens (a degenerate edge or a radius that cannot fit).
fn corner_arc(prev: (f32, f32, f32), v: (f32, f32, f32), next: (f32, f32, f32)) -> Option<CornerArc> {
    let (vx, vy, base) = v;
    let (Some((dinx, diny)), Some((doutx, douty))) =
        (unit(vx - prev.0, vy - prev.1), unit(next.0 - vx, next.1 - vy))
    else {
        return None;
    };
    let turn = (dinx * douty - diny * doutx).atan2(dinx * doutx + diny * douty);
    let half_tan = (turn.abs() / 2.0).tan();
    let cut = (base * half_tan)
        .min((vx - prev.0).hypot(vy - prev.1) * 0.5)
        .min((next.0 - vx).hypot(next.1 - vy) * 0.5);
    if !cut.is_finite() || cut <= 0.01 {
        return None;
    }
    let radius = cut / half_tan;
    Some(CornerArc {
        dinx,
        diny,
        doutx,
        douty,
        turn,
        radius,
        ax: vx - dinx * cut,
        ay: vy - diny * cut,
        bx: vx + doutx * cut,
        by: vy + douty * cut,
    })
}

/// Emits the closed rounded polygon: straight runs between corners, cubic
/// arcs inside them (kappa on the sweep). A radius that cannot fit its
/// edges just sharpens; radii of zero are plain vertices.
fn add_outline(pb: &mut PathBuilder, pts: &[(f32, f32, f32)]) {
    let n = pts.len();
    let mut started = false;
    for i in 0..n {
        let prev = pts[(i + n - 1) % n];
        let (vx, vy, _) = pts[i];
        let next = pts[(i + 1) % n];
        let Some(arc) = corner_arc(prev, pts[i], next) else {
            if started {
                pb.line_to(vx, vy);
            } else {
                pb.move_to(vx, vy);
                started = true;
            }
            continue;
        };
        if started {
            pb.line_to(arc.ax, arc.ay);
        } else {
            pb.move_to(arc.ax, arc.ay);
            started = true;
        }
        // G1 join: the arc's end tangents are the adjoining edge
        // directions, so the fillet meets both straight runs smoothly.
        let kappa = (arc.turn.abs() / 4.0).tan() * 4.0 / 3.0;
        pb.cubic_to(
            arc.ax + arc.dinx * kappa * arc.radius,
            arc.ay + arc.diny * kappa * arc.radius,
            arc.bx - arc.doutx * kappa * arc.radius,
            arc.by - arc.douty * kappa * arc.radius,
            arc.bx,
            arc.by,
        );
    }
    if started {
        pb.close();
    }
}

fn unit(dx: f32, dy: f32) -> Option<(f32, f32)> {
    let len = dx.hypot(dy);
    (len > 0.01).then(|| (dx / len, dy / len))
}

fn solid(color: (u8, u8, u8), alpha: u8) -> Paint<'static> {
    Paint {
        shader: Shader::SolidColor(tiny_skia::Color::from_rgba8(color.0, color.1, color.2, alpha)),
        anti_alias: true,
        ..Paint::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::profile;

    const SURFACE: Rgba = Rgba::rgb(0xfc, 0xf5, 0xf3); // the preset's `bg` token

    fn ink_geometry(w: u32, h: u32) -> FrameGeometry {
        let doc = profile::document().expect("the Ink preset parses");
        FrameGeometry::from_config(&doc.desktop, w, h).expect("the preset enables the desktop")
    }

    fn drawer(from: f32, to: f32, depth: f32) -> Span {
        Span { from, to, depth, radius: 0.0 }
    }

    fn rect(x: i32, y: i32, w: u32, h: u32) -> PixelRect {
        PixelRect { x, y, width: w, height: h }
    }

    fn overlaps(a: &PixelRect, b: &PixelRect) -> bool {
        a.x < b.x + b.width as i32
            && b.x < a.x + a.width as i32
            && a.y < b.y + b.height as i32
            && b.y < a.y + a.height as i32
    }

    /// Opaque surface pixel.
    fn surf(p: &Pixmap, x: u32, y: u32) -> bool {
        px(p, x, y) == [0xfc, 0xf5, 0xf3, 255]
    }

    /// Raw premultiplied RGBA bytes.
    fn px(p: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * p.width() + x) * 4) as usize;
        p.data()[i..i + 4].try_into().expect("rgba")
    }

    fn blit(dst: &mut Pixmap, src: &Pixmap, at: PixelRect) {
        let (dw, sw, aw) = (dst.width() as usize, src.width() as usize, at.width as usize);
        let (d, s) = (dst.pixels_mut(), src.pixels());
        for row in 0..at.height as usize {
            let si = row * sw;
            let di = (at.y as usize + row) * dw + at.x as usize;
            d[di..di + aw].copy_from_slice(&s[si..si + aw]);
        }
    }

    /// Strips blitted at their buffers must reproduce one full painting
    /// byte-exactly within the planned spans. The four buffers partition
    /// the painted frame exactly once per pixel; the wallpaper interior
    /// between them belongs to no surface, and the drawer scrim — which
    /// only commits inside planned spans — stays out of it by design.
    fn assert_composite_matches(g: &FrameGeometry, w: u32, h: u32) {
        let plan = g.plan();
        let mut full = Pixmap::new(w, h).expect("pixmap");
        paint_region(&mut full, g, PixelRect { x: 0, y: 0, width: w, height: h }, SURFACE);
        let mut mixed = Pixmap::new(w, h).expect("pixmap");
        let mut owned = vec![false; (w as usize) * (h as usize) * 4];
        for strip in [&plan.left, &plan.top, &plan.right, &plan.bottom] {
            let mut layer = Pixmap::new(strip.buffer.width, strip.buffer.height).expect("strip");
            assert!(paint_strip(&mut layer, g, strip, SURFACE));
            blit(&mut mixed, &layer, strip.buffer);
            for y in strip.buffer.y..strip.buffer.y + strip.buffer.height as i32 {
                let row = y as usize * w as usize * 4;
                for x in strip.buffer.x..strip.buffer.x + strip.buffer.width as i32 {
                    let at = row + x as usize * 4;
                    owned[at..at + 4].fill(true);
                }
            }
        }
        let max = full
            .data()
            .iter()
            .zip(mixed.data())
            .zip(&owned)
            .filter(|(_, owned)| **owned)
            .enumerate()
            .map(|(i, ((x, y), _))| (x.abs_diff(*y), i))
            .max()
            .unwrap_or((0, 0));
        if max.0 != 0 {
            let px = max.1 / 4;
            panic!(
                "strips must composite byte-exactly: max {} at ({}, {}) full {:?} mixed {:?}",
                max.0,
                (px % w as usize),
                (px / w as usize),
                &full.data()[max.1 - max.1 % 4..max.1 - max.1 % 4 + 4],
                &mixed.data()[max.1 - max.1 % 4..max.1 - max.1 % 4 + 4]
            );
        }
        assert_eq!(max.0, 0, "strips must composite byte-exactly: max {}", max.0);
    }

    /// tiny_skia's rounded premultiply (`premultiply_u8`), mirrored so
    /// the scrim proofs can spell the exact committed bytes.
    fn premul(c: u8, a: u8) -> u8 {
        let prod = u32::from(c) * u32::from(a) + 128;
        ((prod + (prod >> 8)) >> 8) as u8
    }

    /// The scrim bytes the strips commit over transparent wallpaper:
    /// the frame's ink tone at [`DIM_ALPHA`], premultiplied.
    fn dim_bytes() -> [u8; 4] {
        [
            premul(SHADOW_INK.0, DIM_ALPHA),
            premul(SHADOW_INK.1, DIM_ALPHA),
            premul(SHADOW_INK.2, DIM_ALPHA),
            DIM_ALPHA,
        ]
    }

    #[test]
    fn a_session_open_dims_the_wallpaper_outside_its_body() {
        // F16 S4: the reference dims ONLY while the session drawer is
        // open (ContentWindow.qml's session scrim). The session box on
        // the right edge with the scrim fraction at 1:
        let mut g = ink_geometry(1920, 1080);
        g.right = drawer(296.0, 784.0, 88.0);
        g.scrim = 1.0;
        let plan = g.plan();
        let mut layer = Pixmap::new(plan.right.buffer.width, plan.right.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, &plan.right, SURFACE));
        let dim = dim_bytes();
        let strip_x = plan.right.buffer.x as u32;
        let strip_y = plan.right.buffer.y as u32;
        // The drawer body stays lit paper — the scrim never covers it.
        assert_eq!(px(&layer, (1920 - 40) - strip_x, 540 - strip_y), [0xfc, 0xf5, 0xf3, 255]);
        // The wallpaper above the body takes the flat scrim, exact tone
        // (the pinned ink at 40%), well clear of every shadow ring.
        assert_eq!(px(&layer, (1920 - 40) - strip_x, 280 - strip_y), dim, "scrim above the body");
        assert_eq!(px(&layer, (1920 - 40) - strip_x, 800 - strip_y), dim, "scrim below the body");
        // The frame band at the screen's edge never dims.
        assert_eq!(px(&layer, (1920 - 3) - strip_x, 540 - strip_y), [0xfc, 0xf5, 0xf3, 255]);
    }

    #[test]
    fn a_hover_drawer_never_dims_the_wallpaper() {
        // F16 S4: a drawer opened by hover — the dashboard, the corner,
        // the OSD panel — leaves the wallpaper's pixels untouched. The
        // scrim fraction stays 0: the spans carve, nothing dims.
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 90.0);
        g.corner = Span { from: 1548.0, to: 1920.0, depth: 200.0, radius: 0.0 };
        g.osd = drawer(296.0, 784.0, 62.0);
        let plan = g.plan();
        let mut layer = Pixmap::new(plan.top.buffer.width, plan.top.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, &plan.top, SURFACE));
        // Wallpaper west of the dashboard body, beyond every shadow
        // ring: exactly transparent, byte for byte.
        assert_eq!(px(&layer, 700 - 73, 50), [0, 0, 0, 0], "hover drawer: no scrim");
        // And the OSD panel's body paints lit paper, never a dimmed mix.
        let mut right = Pixmap::new(plan.right.buffer.width, plan.right.buffer.height).expect("strip");
        assert!(paint_strip(&mut right, &g, &plan.right, SURFACE));
        let strip_x = plan.right.buffer.x as u32;
        assert_eq!(px(&right, (1920 - 40) - strip_x, 540), [0xfc, 0xf5, 0xf3, 255]);
    }

    #[test]
    fn the_scrim_alpha_follows_the_session_depth_fraction() {
        // The wiring feeds the eased session depth fraction; the fill
        // alpha scales with it — a fading drawer fades its scrim.
        let mut g = ink_geometry(1920, 1080);
        g.right = drawer(296.0, 784.0, 88.0);
        g.scrim = 0.5;
        let mut full = Pixmap::new(1920, 1080).expect("pixmap");
        paint_region(&mut full, &g, PixelRect { x: 0, y: 0, width: 1920, height: 1080 }, SURFACE);
        let half = [
            premul(SHADOW_INK.0, DIM_ALPHA / 2),
            premul(SHADOW_INK.1, DIM_ALPHA / 2),
            premul(SHADOW_INK.2, DIM_ALPHA / 2),
            DIM_ALPHA / 2,
        ];
        // Wallpaper west of the session box (depth 88 → wall at 1832),
        // clear of the shadow reach.
        assert_eq!(px(&full, 1700, 540), half, "half the session: half the scrim");
        // Zero stays exactly zero — a hover drawer paints no residue.
        let mut g = ink_geometry(1920, 1080);
        g.right = drawer(296.0, 784.0, 88.0);
        let mut full = Pixmap::new(1920, 1080).expect("pixmap");
        paint_region(&mut full, &g, PixelRect { x: 0, y: 0, width: 1920, height: 1080 }, SURFACE);
        assert_eq!(px(&full, 1700, 540), [0, 0, 0, 0], "scrim 0 paints nothing");
    }

    #[test]
    fn the_osd_panel_carves_its_right_edge_notch_and_yields_to_the_session() {
        let mut g = ink_geometry(1920, 1080);
        g.osd = drawer(296.0, 784.0, 62.0);
        let plan = g.plan();
        // The right strip grows over the panel's box (+ shadow reach).
        assert_eq!(plan.right.buffer.width, 62 + 9 + 1);
        let mut layer = Pixmap::new(plan.right.buffer.width, plan.right.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, &plan.right, SURFACE));
        let strip_x = plan.right.buffer.x as u32;
        // The box interior is lit paper (the panel's body).
        assert_eq!(px(&layer, (1920 - 40) - strip_x, 540), [0xfc, 0xf5, 0xf3, 255], "osd body paper");
        // The box is interactive: an input rect covers its interior.
        assert!(
            plan.right.input.iter().any(|rect| {
                let (x1, y1) = (rect.x + rect.width as i32, rect.y + rect.height as i32);
                rect.x <= 1900 && 1900 < x1 && rect.y <= 540 && 540 < y1
            }),
            "the panel box is a pointer target"
        );
        // With the session showing instead, the deeper session box owns
        // the carve: the OSD's shallower wall never cuts.
        let mut g = ink_geometry(1920, 1080);
        g.right = drawer(296.0, 784.0, 88.0);
        g.osd = drawer(296.0, 784.0, 62.0);
        let plan = g.plan();
        let mut layer = Pixmap::new(plan.right.buffer.width, plan.right.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, &plan.right, SURFACE));
        let strip_x = plan.right.buffer.x as u32;
        // Depth 70 sits inside the session box (88 deep) but OUTSIDE
        // the OSD's (62): the session's carve covers it.
        assert_eq!(px(&layer, (1920 - 70) - strip_x, 540), [0xfc, 0xf5, 0xf3, 255], "session owns the carve");
    }

    #[test]
    fn the_body_keeps_rounded_inner_corners_over_the_dim() {
        // F16 S4: the dimming drawer is the session (scrim 1.0).
        let mut g = ink_geometry(1920, 1080);
        g.right = drawer(296.0, 784.0, 88.0);
        g.scrim = 1.0;
        let plan = g.plan();
        let mut layer = Pixmap::new(plan.right.buffer.width, plan.right.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, &plan.right, SURFACE));
        let strip_x = plan.right.buffer.x as u32;
        let strip_y = plan.right.buffer.y as u32;
        // Inside the inner corner's arc (r 25 around (1857, 321), the
        // box's top-left inner corner) the body is lit paper; just
        // outside the arc the scrimmed wallpaper carries the fillet's
        // shadow — the rounded inner corner reads against the dim
        // exactly like the reference's panel corners.
        assert_eq!(
            px(&layer, (1920 - 70) - strip_x, 330 - strip_y),
            [0xfc, 0xf5, 0xf3, 255],
            "paper inside the arc"
        );
        let outside = px(&layer, (1920 - 95) - strip_x, 318 - strip_y);
        assert!(outside[3] > DIM_ALPHA, "scrim and fillet shadow outside the arc: {outside:?}");
    }

    #[test]
    fn the_dim_never_leaves_the_planned_strip_buffers() {
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 90.0);
        g.right = drawer(400.0, 560.0, 120.0);
        g.scrim = 1.0;
        let plan = g.plan();
        let mut composed = Pixmap::new(1920, 1080).expect("canvas");
        for strip in [&plan.left, &plan.top, &plan.right, &plan.bottom] {
            let mut layer = Pixmap::new(strip.buffer.width, strip.buffer.height).expect("strip");
            assert!(paint_strip(&mut layer, &g, strip, SURFACE));
            blit(&mut composed, &layer, strip.buffer);
        }
        // Every pixel outside the four planned buffers stays untouched:
        // the scrim only ever commits inside planned spans.
        for (x, y) in [(960u32, 540u32), (300, 700), (1500, 300), (960, 1040)] {
            assert_eq!(px(&composed, x, y), [0, 0, 0, 0], "unplanned pixel at ({x},{y})");
        }
    }

    #[test]
    fn the_hover_drawer_threshold_keeps_the_wallpaper_transparent() {
        // F16 S4, threshold half: an inert span carves nothing; past it
        // the notch opens but the wallpaper still takes NO scrim (the
        // scrim fraction only moves for the session drawer).
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 6.0);
        let plan = g.plan();
        let mut layer = Pixmap::new(plan.top.buffer.width, plan.top.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, &plan.top, SURFACE));
        assert_eq!(px(&layer, 700 - 73, 17), [0, 0, 0, 0], "inert span dims nothing");
        g.top.depth = 20.0;
        let plan = g.plan();
        let mut layer = Pixmap::new(plan.top.buffer.width, plan.top.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, &plan.top, SURFACE));
        assert_eq!(px(&layer, 700 - 73, 25), [0, 0, 0, 0], "an open hover notch brings NO scrim");
        // The notification corner alone — no edge notch — dims not at
        // all either: the corner body stays lit, its wallpaper clean.
        let mut g = ink_geometry(1920, 1080);
        g.corner = Span { from: 1548.0, to: 1920.0, depth: 200.0, radius: 0.0 };
        let mut full = Pixmap::new(1920, 1080).expect("pixmap");
        paint_region(&mut full, &g, PixelRect { x: 0, y: 0, width: 1920, height: 1080 }, SURFACE);
        assert_eq!(px(&full, 1700, 100), [0xfc, 0xf5, 0xf3, 255], "corner body lit");
        assert_eq!(px(&full, 300, 540), [0, 0, 0, 0], "wallpaper untouched");
    }

    #[test]
    fn ink_preset_reserves_60_and_three_6px_strips() {
        let g = ink_geometry(1920, 1080);
        assert_eq!(
            g.reservations(),
            [(Edge::Left, 60), (Edge::Top, 6), (Edge::Right, 6), (Edge::Bottom, 6)]
        );
        let plan = g.plan();
        assert_eq!(plan.left.buffer, rect(0, 0, 73, 1080));
        assert_eq!(plan.top.buffer, rect(73, 0, 1847, 19));
        assert_eq!(plan.right.buffer, rect(1904, 19, 16, 1042));
        assert_eq!(plan.bottom.buffer, rect(73, 1061, 1847, 19));
        let strips = [&plan.left, &plan.top, &plan.right, &plan.bottom];
        for (a, b) in strips.iter().zip(strips.iter().skip(1)) {
            assert!(!overlaps(&a.buffer, &b.buffer), "buffers must not overlap");
        }
        assert_eq!(plan.left.input, vec![rect(0, 0, 60, 1080), rect(0, 0, 73, 6), rect(0, 1074, 73, 6)]);
        assert_eq!(plan.top.input, vec![rect(73, 0, 1847, 6), rect(1914, 0, 6, 19)]);
        assert_eq!(plan.right.input, vec![rect(1914, 19, 6, 1042)]);
        assert_eq!(plan.bottom.input, vec![rect(1914, 1061, 6, 19), rect(73, 1074, 1847, 6)]);
    }

    #[test]
    fn disabled_profile_yields_no_geometry() {
        assert!(FrameGeometry::from_config(&crate::desktop::DesktopConfig::default(), 1920, 1080)
            .is_none());
    }

    #[test]
    fn hole_walks_four_notches_in_reference_order() {
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 90.0);
        g.right = drawer(400.0, 560.0, 120.0);
        g.bottom = Span { from: 670.0, to: 1300.0, depth: 604.0, radius: 40.0 };
        g.left = drawer(380.0, 620.0, 200.0);
        let hole = g.hole();
        assert_eq!(hole.len(), 20, "4 screen corners + 4 corners per drawer");
        let expected = [
            (60.0, 6.0, 12.0),
            (800.0, 6.0, 25.0),
            (800.0, 90.0, 25.0),
            (1120.0, 90.0, 25.0),
            (1120.0, 6.0, 25.0),
            (1914.0, 6.0, 12.0),
            (1914.0, 400.0, 25.0),
            (1800.0, 400.0, 25.0),
            (1800.0, 560.0, 25.0),
            (1914.0, 560.0, 25.0),
            (1914.0, 1074.0, 12.0),
            (1300.0, 1074.0, 40.0),
            (1300.0, 476.0, 40.0),
            (670.0, 476.0, 40.0),
            (670.0, 1074.0, 40.0),
            (60.0, 1074.0, 12.0),
            (60.0, 620.0, 25.0),
            (200.0, 620.0, 25.0),
            (200.0, 380.0, 25.0),
            (60.0, 380.0, 25.0),
        ];
        for (got, want) in hole.iter().zip(expected) {
            assert!(
                (got.0 - want.0).abs() < 0.01
                    && (got.1 - want.1).abs() < 0.01
                    && (got.2 - want.2).abs() < 0.01,
                "corner {got:?} != {want:?}"
            );
        }
    }

    #[test]
    fn extreme_spans_clamp_into_the_frame() {
        let mut g = ink_geometry(1920, 1080);
        g.top = Span { from: -100.0, to: 99_999.0, depth: 900.0, radius: 0.0 };
        let hole = g.hole();
        assert!(
            hole.iter().any(|c| (c.0 - 60.0).abs() < 0.01 && (c.1 - 900.0).abs() < 0.01),
            "notch clamped to the rail: {hole:?}"
        );
        let plan = g.plan();
        for strip in [&plan.left, &plan.top, &plan.right, &plan.bottom] {
            assert!(strip.buffer.width > 0 && strip.buffer.height > 0);
            assert!(strip.buffer.x >= 0 && strip.buffer.y >= 0);
            assert!(strip.buffer.x + strip.buffer.width as i32 <= 1920);
            assert!(strip.buffer.y + strip.buffer.height as i32 <= 1080);
        }
        // Inverted and too-shallow spans stay inert (reference thresholds).
        g.top = Span { from: 900.0, to: 400.0, depth: 50.0, radius: 0.0 };
        assert_eq!(g.hole().len(), 4);
        g.top = drawer(800.0, 1100.0, 3.0);
        assert_eq!(g.hole().len(), 4);
        // A zero radius falls back to the profile's drawer radius.
        g.bottom = drawer(670.0, 1300.0, 604.0);
        assert!(g.hole().iter().any(|c| (c.2 - 25.0).abs() < 0.01 && (c.1 - 476.0).abs() < 0.01));
        // Small screens and a rail wider than the screen still plan.
        let small = ink_geometry(200, 200);
        let plan = small.plan();
        for strip in [&plan.left, &plan.top, &plan.right, &plan.bottom] {
            assert!(strip.buffer.x + strip.buffer.width as i32 <= 200);
            assert!(strip.buffer.y + strip.buffer.height as i32 <= 200);
        }
        let tiny = ink_geometry(50, 50);
        assert_eq!(tiny.reservations()[0], (Edge::Left, 44), "rail clamps to the screen");
        assert_eq!(tiny.hole()[0], (44.0, 6.0, 12.0));
    }

    #[test]
    fn idle_buffers_stay_thin_strips() {
        let g = ink_geometry(1920, 1080);
        let plan = g.plan();
        let mut total = 0u64;
        for strip in [&plan.left, &plan.top, &plan.right, &plan.bottom] {
            let area = strip.buffer.width as u64 * strip.buffer.height as u64;
            assert!(area < 1_920 * 1_080, "no idle buffer spans the full screen");
            total += area;
        }
        assert!(
            total * 10 < 1_920 * 1_080,
            "idle strips must stay under 10% of the screen: {total}"
        );
    }

    #[test]
    fn strips_composite_exactly_to_the_monolithic_frame() {
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 90.0);
        g.right = drawer(400.0, 560.0, 120.0);
        g.bottom = Span { from: 670.0, to: 1300.0, depth: 604.0, radius: 40.0 };
        g.left = drawer(380.0, 620.0, 200.0);
        let plan = g.plan();
        assert_eq!(plan.left.buffer, rect(0, 0, 210, 1080));
        assert_eq!(plan.top.buffer, rect(210, 0, 1710, 100));
        assert_eq!(plan.right.buffer, rect(1790, 100, 130, 366));
        assert_eq!(plan.bottom.buffer, rect(210, 466, 1710, 614));
        assert_composite_matches(&g, 1920, 1080);
    }

    #[test]
    fn pixels_show_corners_shadow_and_transparent_margins() {
        let g = ink_geometry(1920, 1080);
        let plan = g.plan();
        let strip_pix = |strip: &StripPlan| {
            let mut layer =
                Pixmap::new(strip.buffer.width, strip.buffer.height).expect("strip pixmap");
            assert!(paint_strip(&mut layer, &g, strip, SURFACE));
            layer
        };
        let rail = strip_pix(&plan.left);
        // Rail paper, then the concave inside corner of the wallpaper:
        // the paper wedge hugs the screen corner, the wallpaper side of
        // the arc takes the stacked shadow.
        assert!(surf(&rail, 30, 540));
        assert!(surf(&rail, 62, 8), "paper wedge inside the screen corner");
        let shadow = px(&rail, 70, 8);
        assert!(shadow[3] > 10 && shadow[3] <= 34, "corner shadow: {shadow:?}");
        assert!(surf(&rail, 59, 540));
        assert!(px(&rail, 62, 540)[3] > 10, "straight rail shadow");
        assert_eq!(px(&rail, 71, 540)[3], 0, "transparent inward margin");
        // Top strip: opaque band, stacked shadow falloff, transparent below.
        let top = strip_pix(&plan.top);
        let x = 960 - 73;
        assert!(surf(&top, x, 2));
        let a = |y: u32| px(&top, x, y)[3];
        assert!(a(6) >= 40, "innermost ring stacks to full ink: {}", a(6));
        assert!(a(6) > a(8) && a(8) > a(10) && a(10) > a(13) && a(13) > 0);
        assert_eq!(a(17), 0, "transparent inward below the shadow");
        // Right strip: paper at the frame, shadow fading inward.
        let right = strip_pix(&plan.right);
        assert!(surf(&right, 1917 - 1904, 540 - 19));
        assert!(px(&right, 1912 - 1904, 540 - 19)[3] > 10);
        assert_eq!(px(&right, 1904 - 1904, 540 - 19)[3], 0);
    }

    #[test]
    fn top_drawer_renders_paper_shadow_and_concave_fillet() {
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 90.0);
        let plan = g.plan();
        assert_eq!(plan.top.buffer, rect(73, 0, 1847, 100), "edge-local growth");
        assert_eq!(
            plan.top.input,
            vec![rect(73, 0, 1847, 6), rect(1914, 0, 6, 100), rect(800, 0, 320, 65), rect(825, 65, 270, 25)]
        );
        let mut layer = Pixmap::new(1847, 100).expect("strip pixmap");
        assert!(paint_strip(&mut layer, &g, &plan.top, SURFACE));
        let x = 960 - 73;
        assert!(surf(&layer, x, 50), "drawer paper");
        assert!(px(&layer, x, 92)[3] > 10, "shadow under the drawer");
        let (near, far) = (px(&layer, x, 92)[3], px(&layer, x, 98)[3]);
        assert!(far > 0 && far < near, "falloff under the drawer");
        // Past the shadow's reach the wallpaper returns to exactly
        // transparent: a hover drawer dims nothing (F16 S4 — the
        // scrim rides the session alone).
        assert_eq!(
            px(&layer, x, 99),
            [0, 0, 0, 0],
            "no scrim past the shadow reach: {:?}",
            px(&layer, x, 99)
        );
        // Concave fillet at the notch corner (800, 6): paper fills the
        // wedge between the arc and the corner, shadow on the wallpaper.
        assert!(surf(&layer, 795 - 73, 13), "paper inside the concave fillet");
        assert!(px(&layer, 785 - 73, 12)[3] > 8, "wallpaper shadow outside the fillet");
    }

    #[test]
    fn input_regions_follow_owning_buffers_and_rounded_corners() {
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 90.0);
        g.right = drawer(400.0, 560.0, 120.0);
        g.bottom = Span { from: 670.0, to: 1300.0, depth: 604.0, radius: 40.0 };
        g.left = drawer(380.0, 620.0, 200.0);
        let plan = g.plan();
        let covers = |s: &StripPlan, x: i32, y: i32| {
            s.input.iter().any(|r| x >= r.x && y >= r.y && x < r.x + r.width as i32 && y < r.y + r.height as i32)
        };
        // A drawer crossing two buffers routes a piece to each owning strip
        // (fixture: pixel 1850,500 belongs to bottom); rounded inward
        // corners exclude wallpaper, interiors stay live.
        assert!(covers(&plan.right, 1850, 450) && covers(&plan.bottom, 1850, 500));
        assert!(!covers(&plan.top, 800, 89) && !covers(&plan.top, 1119, 89));
        assert!(covers(&plan.top, 830, 50) && covers(&plan.top, 830, 80));
        assert!(!covers(&plan.left, 199, 381) && !covers(&plan.left, 199, 619));
        assert!(covers(&plan.left, 100, 500));
        assert!(!covers(&plan.right, 1801, 401) && !covers(&plan.right, 1801, 559));
        assert!(covers(&plan.right, 1850, 430));
        assert!(!covers(&plan.bottom, 671, 477) && !covers(&plan.bottom, 1299, 477));
        assert!(covers(&plan.bottom, 985, 600));
    }

    #[test]
    fn fractional_depths_keep_boundaries_and_composition() {
        // Fractional top depth once truncated the seams, dropping a row;
        // spans are canonicalized to physical pixels before any geometry.
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(800.0, 1120.0, 90.5);
        assert_eq!(g.plan().top.buffer, rect(73, 0, 1847, 101));
        assert_eq!(g.plan().right.buffer, rect(1904, 101, 16, 960), "no row lost");
        assert_composite_matches(&g, 1920, 1080);
        // Fractional spans on every edge still compose the full frame.
        let mut s = ink_geometry(480, 320);
        s.top = drawer(130.0, 340.0, 70.5);
        s.right = drawer(110.0, 210.0, 90.25);
        s.bottom = drawer(140.0, 330.0, 110.5);
        s.left = drawer(90.0, 230.0, 150.25);
        assert_composite_matches(&s, 480, 320);
    }

    #[test]
    fn seams_dodge_every_fillet_arc() {
        // This arrangement puts bottom-drawer fillet arcs squarely across
        // the rail seam's ideal position and right-drawer arcs across the
        // bottom seam's; a cut cubic steps differently after clipping and
        // would break byte-exact composition. The planner must walk each
        // seam clear of every arc box.
        let mut g = ink_geometry(1920, 1080);
        g.top = drawer(300.0, 500.0, 40.5);
        g.right = drawer(500.0, 700.0, 60.25);
        g.bottom = Span { from: 280.0, to: 900.0, depth: 300.5, radius: 40.0 };
        g.left = drawer(200.0, 400.0, 300.25);
        let boxes = arc_boxes(&g);
        assert!(!boxes.is_empty());
        let plan = g.plan();
        let (lx, ty) = (plan.left.buffer.width as i32, plan.top.buffer.height as i32);
        let (rx, by) = (plan.right.buffer.x, plan.bottom.buffer.y);
        for &(x0, x1, y0, y1) in &boxes {
            assert!(!(x0 <= lx && lx <= x1), "left seam {lx} cuts arc box x {x0}..{x1}");
            assert!(
                !(x0 <= rx && rx <= x1 && y0 < by && ty < y1),
                "right seam {rx} cuts arc box x {x0}..{x1} y {y0}..{y1}"
            );
            assert!(
                !(y0 <= ty && ty <= y1 && lx < x1),
                "top seam {ty} cuts arc box x {x0}..{x1} y {y0}..{y1}"
            );
            assert!(
                !(y0 <= by && by <= y1 && lx < x1),
                "bottom seam {by} cuts arc box x {x0}..{x1} y {y0}..{y1}"
            );
        }
        assert_composite_matches(&g, 1920, 1080);
    }

    #[test]
    fn a_notification_corner_carves_its_body_and_deepens_the_top_strip() {
        let mut g = ink_geometry(1920, 1080);
        let idle = g.plan();
        g.corner = Span { from: 1548.0, to: 1920.0, depth: 200.0, radius: 0.0 };
        // The plain top-right screen corner is gone from the hole…
        let hole = g.hole();
        assert!(
            !hole.iter().any(|c| (c.0 - 1914.0).abs() < 0.01 && (c.1 - 6.0).abs() < 0.01),
            "the screen corner must be replaced: {hole:?}"
        );
        // …by the bite carved out of the wallpaper: off the top edge at
        // the box's left edge, down to its depth, east to the wallpaper
        // edge. Every traced corner takes the drawer radius.
        for want in [(1548.0, 6.0), (1548.0, 200.0), (1914.0, 200.0)] {
            assert!(
                hole.iter().any(|c| (c.0 - want.0).abs() < 0.01 && (c.1 - want.1).abs() < 0.01),
                "the corner trace misses {want:?}: {hole:?}"
            );
        }
        // The corner grows out of the TOP edge, so the top strip deepens
        // over the body (+ shadow reach + dodge headroom for the fillet
        // arcs); the right strip keeps its idle buffer, as do left/bottom.
        let plan = g.plan();
        assert_eq!(plan.left.buffer, idle.left.buffer);
        assert_eq!(plan.bottom.buffer, idle.bottom.buffer);
        assert_eq!(plan.right.buffer.width, idle.right.buffer.width, "the band stays idle-wide");
        assert_eq!(plan.right.buffer.x, idle.right.buffer.x);
        assert_eq!(plan.top.buffer.x, idle.top.buffer.x);
        assert_eq!(plan.top.buffer.width, idle.top.buffer.width);
        assert!(
            plan.top.buffer.height >= 210,
            "top strip must cover the 200 px body + shadow: {:?}",
            plan.top.buffer
        );
        // The interactive rects cover the carved body in the strip that
        // owns its pixels, minus the rounded bottom corners.
        let covers = |s: &StripPlan, x: i32, y: i32| {
            s.input
                .iter()
                .any(|r| x >= r.x && y >= r.y && x < r.x + r.width as i32 && y < r.y + r.height as i32)
        };
        assert!(covers(&plan.top, 1700, 3), "band sliver in the top strip");
        assert!(covers(&plan.top, 1700, 100), "body in the top strip");
        assert!(covers(&plan.top, 1850, 190), "caps in the top strip");
        assert!(!covers(&plan.top, 1560, 196), "rounded bottom-left corner excluded");
        assert!(!covers(&plan.top, 1910, 196), "rounded bottom-right corner excluded");
        // The pixel contract holds with a corner in the hole.
        assert_composite_matches(&g, 1920, 1080);
    }

    #[test]
    fn the_corner_body_paints_paper_where_wallpaper_dims() {
        // Independent proof (painted output and input rects, never the
        // outline itself): the carved body is opaque paper — the drawer's
        // backdrop, exactly like every notch's interior — while the
        // neighboring wallpaper takes the drawer scrim (the frame bands
        // stay paper, the ink shadow stacks over the scrim, and the input
        // region covers the body it claims). Idle wallpaper stays
        // transparent — `pixels_show_corners_shadow_and_transparent_margins`
        // pins that.
        let mut g = ink_geometry(1920, 1080);
        g.corner = Span { from: 1548.0, to: 1920.0, depth: 200.0, radius: 0.0 };
        let plan = g.plan();
        // Monolithic painting of the whole frame.
        let mut full = Pixmap::new(1920, 1080).expect("pixmap");
        paint_region(&mut full, &g, PixelRect { x: 0, y: 0, width: 1920, height: 1080 }, SURFACE);
        let px = |p: &Pixmap, x: u32, y: u32| -> [u8; 4] {
            let i = ((y * p.width() + x) * 4) as usize;
            p.data()[i..i + 4].try_into().expect("rgba")
        };
        let paper = [SURFACE.r, SURFACE.g, SURFACE.b, 255];
        let clean = [0u8, 0, 0, 0];
        for (label, x, y, want) in [
            ("body center", 1700u32, 100u32, paper),
            ("body near its left edge", 1560, 50, paper),
            ("band above the body", 1700, 2, paper),
            ("band beside the body", 1917, 100, paper),
            // F16 S4: the corner is a hover drawer — its wallpaper
            // takes NO scrim, only the thin shadow rings near the walls.
            ("wallpaper west of the body", 1530, 100, clean),
            ("wallpaper below the shadow", 1700, 215, clean),
        ] {
            assert_eq!(px(&full, x, y), want, "{label} at ({x},{y})");
        }
        // The ink shadow stacks over the scrim south of the body.
        let shadow = px(&full, 1700, 202);
        assert!(shadow[3] > 0 && shadow[3] < 255, "shadow at (1700,202): {shadow:?}");
        assert!(
            shadow[0] < 60 && shadow[0] >= shadow[2],
            "dark ink tone, not paper: {shadow:?}"
        );
        // The same points from the SHIPPED top strip (the surface that
        // owns the body): strip pixels agree with the monolithic painting.
        let top = &plan.top;
        let mut layer = Pixmap::new(top.buffer.width, top.buffer.height).expect("strip");
        assert!(paint_strip(&mut layer, &g, top, SURFACE));
        for (x, y) in [(1700u32, 100u32), (1700, 2), (1540, 100), (1700, 205)] {
            let (lx, ly) = (x - top.buffer.x as u32, y - top.buffer.y as u32);
            assert_eq!(px(&layer, lx, ly), px(&full, x, y), "strip vs full at ({x},{y})");
        }
        // And the input region independently covers the body it claims.
        let covers = |x: i32, y: i32| {
            top.input.iter().any(|r| {
                x >= r.x && y >= r.y && x < r.x + r.width as i32 && y < r.y + r.height as i32
            })
        };
        assert!(covers(1700, 100) && covers(1560, 50), "input covers the painted body");
        assert!(!covers(1530, 100), "input stops at the wallpaper");
    }

    #[test]
    fn a_closed_corner_leaves_the_whole_plan_untouched() {
        let mut g = ink_geometry(1920, 1080);
        let idle = g.plan();
        // Below the activation threshold the corner does not exist.
        g.corner = Span { from: 1548.0, to: 1920.0, depth: 6.0, radius: 0.0 };
        assert_eq!(g.plan(), idle);
        assert_eq!(g.hole().len(), 4);
        // Open, it moves the plan; closed again, the idle plan returns
        // exactly — the round trip a drawer animation replans every frame.
        g.corner = Span { from: 1548.0, to: 1920.0, depth: 200.0, radius: 0.0 };
        assert!(g.plan() != idle);
        g.corner = Span::CLOSED;
        assert_eq!(g.plan(), idle);
    }

    #[test]
    fn span_activation_thresholds_follow_the_reference() {
        let mut g = ink_geometry(1920, 1080);
        g.left = Span { from: 400.0, to: 600.0, depth: 60.0, radius: 0.0 };
        assert_eq!(g.hole().len(), 4, "depth == rail stays inert");
        g.left.depth = 60.6;
        assert_eq!(g.hole().len(), 8, "past BAR + 0.5 the notch opens");
        g.top = drawer(800.0, 1100.0, 6.0);
        assert_eq!(g.hole().len(), 8, "depth == border stays inert");
        g.top.depth = 6.6;
        assert_eq!(g.hole().len(), 12);
    }
}
