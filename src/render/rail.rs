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
//! Scope limits (S1/S2, T3): only the configured rail groups render — the
//! reference's logo, dashboard button, layout switcher, rotated now-playing
//! title and status/power pills are not module kinds in the config model
//! (their panels belong to T5-T7). Workspaces render the slots the model
//! actually carries (the reference's empty-workspace faint dots need a
//! workspace count the model does not track); the now-playing gate matches
//! the reference (visible only while a track plays), drawn as the note
//! glyph.
#![allow(dead_code)] // consumed by tests now and the T4 Wayland mapping next

use crate::audio::Device;
use crate::config::{ModuleKind, Value};
use crate::icons;
use crate::layout::Rect as LayoutRect;
use crate::media::PlaybackStatus;
use crate::theme::Rgba;

use super::{
    dimmed, draw_bell_icon, draw_icon, draw_mic_icon, draw_speaker_icon, fill_circle,
    fill_rounded, rgba, rect_contains, stroke_arc, stroke_polyline, BarConfig, BarModel, Rect,
    TextEngine, TextSpec, SPIKE_TEXT,
};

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

/// What a click on a rail item means. T4 routes these to the same actions
/// the horizontal bar routes (workspace focus, SNI activate, notification
/// center, audio panel); `Clock` and `Media` stay reserved until their
/// desktop panels land (T6).
#[derive(Clone, Debug, PartialEq)]
pub enum RailTarget {
    /// Focus the workspace at this index of `BarModel::workspaces`.
    Workspace { index: usize },
    /// The stacked clock block (reserved; T6 decides the desktop action).
    Clock,
    /// The now-playing note (reserved; T6's dashboard media tab).
    Media,
    /// Toggle the notification center (the horizontal bell's action).
    Notifications,
    /// Open the shared audio panel for this device.
    Audio { device: Device },
    /// Activate the SNI item with this key.
    Tray { key: String },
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
    Note(Rect),
    Bell(Rect),
    Speaker(Rect),
    Mic(Rect),
    Tray(Rect, String),
}

impl Block {
    fn rect(&self) -> Rect {
        match self {
            Block::Workspaces { pill, .. } => *pill,
            Block::Clock { rect, .. }
            | Block::Note(rect)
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
            Block::Note(rect) => Block::Note(map(rect)),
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
}

fn move_x(rect: Rect, dx: f32) -> Rect {
    (rect.0 + dx, rect.1, rect.2, rect.3)
}

/// Lays the configured rail groups out for one screen height: groups stack
/// top to bottom from the pad and the free height splits evenly between
/// them (the reference's two equal Spacers, generalized to N groups).
fn plan(config: &BarConfig, model: &BarModel, height: f32) -> (RailLayout, Vec<Block>) {
    let rail_w = config.document.desktop.rail.width as f32;
    let mut groups: Vec<GroupPlan> = Vec::new();
    for (group_index, group) in config.document.desktop.rail.groups.iter().enumerate() {
        let mut plan = GroupPlan::empty();
        for module_id in &group.modules {
            let Some(decl) = config.document.modules.get(module_id) else {
                continue; // defensive: the parser rejects these for real
            };
            match decl.kind {
                ModuleKind::Workspaces => workspaces(&mut plan, rail_w, group_index, module_id, model),
                ModuleKind::Clock => clock(&mut plan, rail_w, group_index, module_id, model),
                ModuleKind::Media => note(&mut plan, rail_w, group_index, module_id, model),
                ModuleKind::Notifications => {
                    chip(&mut plan, rail_w, group_index, module_id, RailTarget::Notifications, Block::Bell);
                }
                ModuleKind::Audio => audio(&mut plan, rail_w, group_index, module_id),
                ModuleKind::Tray => tray(&mut plan, rail_w, group_index, module_id, model),
                // The reference bar has no focused-app slot; a configured
                // one contributes nothing to the rail.
                ModuleKind::FocusedApp => {}
            }
        }
        groups.push(plan);
    }

    let content: f32 = groups.iter().map(|group| group.height).sum();
    // Invisible (empty) groups never consume a spacer slot: the gaps go
    // between the groups that actually rendered something.
    let placed = groups.iter().filter(|group| group.height > 0.0).count();
    let gap = if placed > 1 {
        ((height - 2.0 * RAIL_PAD - content) / (placed - 1) as f32).max(0.0)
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

fn workspaces(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str, model: &BarModel) {
    let count = model.workspaces.len();
    if count == 0 {
        return;
    }
    let pill_h = 2.0 * PILL_PAD + count as f32 * SLOT + (count - 1) as f32 * WS_GAP;
    let pill = (0.0, 0.0, PILL_W, pill_h);
    let slot_x = cx_in(rail_w, PILL_W) + PILL_PAD;
    let mut slots = Vec::with_capacity(count);
    let mut items = Vec::with_capacity(count);
    for index in 0..count {
        let y = PILL_PAD + index as f32 * (SLOT + WS_GAP);
        let rect = (slot_x, y, SLOT, SLOT);
        slots.push((PILL_PAD, y, SLOT, SLOT));
        items.push(RailItem {
            rect,
            group,
            module: module.to_string(),
            target: RailTarget::Workspace { index },
        });
    }
    plan.push_module(rail_w, group, module, vec![Block::Workspaces { pill, slots }], items);
}

fn clock(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str, model: &BarModel) {
    // "HH:mm" stacks hour over minute (the reference strftime split); a
    // string without ':' draws on one line instead of mangling.
    let (hours, minutes) = match model.time_text.split_once(':') {
        Some((h, m)) => (h.to_string(), Some(m.to_string())),
        None => (model.time_text.clone(), None),
    };
    // "lun 25 dic" -> day "25" over month "dic".
    let words: Vec<&str> = model.date_text.split_whitespace().collect();
    let date = (words.len() >= 2).then(|| {
        (words[words.len() - 2].to_string(), words[words.len() - 1].to_string())
    });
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

fn note(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str, model: &BarModel) {
    // The reference's visible gate: only while a track actually plays.
    let playing = model.media.iter().any(|player| {
        player.status == PlaybackStatus::Playing && !player.track.title.is_empty()
    });
    if !playing {
        return;
    }
    let rect = (cx_in(rail_w, NOTE), 0.0, NOTE, NOTE);
    let item = RailItem { rect, group, module: module.to_string(), target: RailTarget::Media };
    plan.push_module(rail_w, group, module, vec![Block::Note((0.0, 0.0, NOTE, NOTE))], vec![item]);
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

fn tray(plan: &mut GroupPlan, rail_w: f32, group: usize, module: &str, model: &BarModel) {
    let x = cx_in(rail_w, CHIP);
    let mut blocks = Vec::new();
    let mut items = Vec::new();
    for chip_model in &model.tray {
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
                let Some(chip_model) = model.workspaces.get(index) else {
                    continue;
                };
                let cx = (slot.0 + SLOT / 2.0) * s;
                let cy = (slot.1 + SLOT / 2.0) * s;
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
            // The clock-face glyph: a ring with two hands, deep accent.
            let ink = rgba(palette.accent_deep);
            let cx = (x + w / 2.0) * s;
            let cy = (y + (ICON + 1.0) / 2.0) * s;
            stroke_arc(pixmap, cx, cy, 7.0 * s, 0.0, 360.0, 1.6 * s, ink);
            stroke_polyline(pixmap, &[(cx, cy), (cx, cy - 3.6 * s)], 1.6 * s, ink);
            stroke_polyline(pixmap, &[(cx, cy), (cx + 3.2 * s, cy + 1.6 * s)], 1.6 * s, ink);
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
        Block::Note(rect) => {
            // An eighth note: head, stem, flag — accent ink.
            let color = rgba(theme.accent);
            let (x, y, w, h) = *rect;
            let cx = (x + w / 2.0) * s;
            let cy = (y + h / 2.0) * s;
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
    }
}

fn chip_center(rect: Rect, s: f32) -> (f32, f32) {
    ((rect.0 + rect.2 / 2.0) * s, (rect.1 + rect.3 / 2.0) * s)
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

#[cfg(test)]
mod tests {
    use super::{layout_rail, paint_rail, rgba, RailItem, RailLayout, RailTarget};
    use crate::audio::{AudioState, DeviceState};
    use crate::desktop::profile;
    use crate::icons::IconPixmap;
    use crate::media::{PlaybackStatus, PlayerState, TrackMeta};
    use crate::render::{BarModel, Rect};

    // Reference measurements (pinned bar.rs @ 5bed682, verified against
    // preview.jpg): rail 60, pill 40 wide, slots 28 at a 31 pitch, clock
    // icon 18 + 4 pad, digit lines 19 with gap 2, date lines 18/16.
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
            audio: AudioState { output: device(0.75, false), mic: device(0.5, true) },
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
                },
                position_micros: None,
                can_play: true,
                can_pause: true,
                can_go_next: true,
                can_go_previous: true,
            }],
            audio_mic_stale: false,
            audio_panel: None,
            output_bars: Vec::new(),
            settings: None,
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

        // Group heights: pill 164 (5 slots); clock group 130 (block 102
        // + 12 + the playing note 16); system 128 (bell 24 + 12 + audio
        // pair 56 + 12 + tray 24). Fixed = 28 pads + 422 content; the two
        // inter-group gaps split the free 630 evenly (the reference's two
        // equal Spacers).
        let gap = (1080.0 - 28.0 - 164.0 - 130.0 - 128.0) / 2.0;
        assert_eq!(gap, 315.0);

        // Workspaces pill: five 28px slots at a 31 pitch inside a pill
        // that is pill-x + 6 at the left. Item 0 is the first slot.
        let slot0 = rect_of(&layout, "workspaces", 0);
        assert_eq!(slot0, (16.0, 20.0, SLOT, SLOT));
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
                (16.0, 20.0 + SLOT * index as f32 + 3.0 * index as f32, SLOT, SLOT),
                "slot {index}"
            );
            assert_eq!(slot.target, RailTarget::Workspace { index }, "slot {index}");
            assert_eq!(slot.group, 0);
        }

        // Clock block below the first gap, 40 wide.
        let clock = rect_of(&layout, "clock", 0);
        assert_eq!(clock, (10.0, 14.0 + 164.0 + gap, PILL_W, 102.0));

        assert_eq!(item(&layout, "clock", 0).group, 1);
        assert_eq!(item(&layout, "clock", 0).target, RailTarget::Clock);
        // The playing note rides in the clock group, 12 under the block.
        let note = rect_of(&layout, "media", 0);
        assert_eq!(note, (22.0, clock.1 + 102.0 + 12.0, 16.0, 16.0));
        assert_eq!(item(&layout, "media", 0).group, 1);

        // System: bell, speaker, mic, tray chip (24px chips, 12 between
        // modules, 8 inside the audio pair), ending at the bottom pad.
        let bell = rect_of(&layout, "notifications", 0);
        assert_eq!(bell, (18.0, clock.1 + 130.0 + gap, CHIP, CHIP));
        let speaker = rect_of(&layout, "audio", 0);
        assert_eq!(speaker, (18.0, bell.1 + 24.0 + 12.0, CHIP, CHIP));
        let mic = rect_of(&layout, "audio", 1);
        assert_eq!(mic, (18.0, bell.1 + 24.0 + 12.0 + 24.0 + 8.0, CHIP, CHIP));
        assert_eq!(item(&layout, "notifications", 0).target, RailTarget::Notifications);
        assert_eq!(
            item(&layout, "audio", 0).target,
            RailTarget::Audio { device: crate::audio::Device::Output }
        );
        assert_eq!(
            item(&layout, "audio", 1).target,
            RailTarget::Audio { device: crate::audio::Device::Mic }
        );
        // The tray chip follows the mic.
        let tray = rect_of(&layout, "tray", 0);
        assert_eq!(tray, (18.0, mic.1 + 24.0 + 12.0, CHIP, CHIP));
        assert_eq!(item(&layout, "tray", 0).target, RailTarget::Tray { key: "nm-applet".into() });
        // The whole rail ends exactly at the bottom pad.
        let bottom = layout.items.iter().map(|i| i.rect.1 + i.rect.3).fold(0.0, f32::max);
        assert_eq!(bottom, 1080.0 - PAD);
    }

    #[test]
    fn heights_720_800_1080_keep_space_between() {
        let config = config();
        let model = quiet_model();
        // quiet_model: no tray, no note → system = bell + speaker + mic.
        for height in [720.0, 800.0, 1080.0] {
            let layout = layout_rail(&config, &model, height);
            let groups = |module: &str| rect_of(&layout, module, 0).1;
            // The workspaces item is the first slot: the pill starts one
            // pill-pad above it.
            let pill_y = groups("workspaces") - 6.0;
            let clock_y = groups("clock");
            let bell_y = groups("notifications");
            let bell_h = rect_of(&layout, "notifications", 0).3;
            let sys_h = bell_y + bell_h + 12.0 + 24.0 + 8.0 + 24.0 - bell_y;
            assert_eq!(pill_y, PAD, "top group hugs the pad at {height}");
            assert_eq!(
                bell_y + sys_h,
                height - PAD,
                "bottom group ends at the pad at {height}"
            );
            // Equal gaps: the free space splits evenly between the two
            // inter-group gaps (reference Spacers).
            let top = PAD + 164.0;
            assert_eq!(clock_y - top, bell_y - (clock_y + 102.0), "equal gaps at {height}");
            assert!(clock_y - top >= 0.0, "non-negative gap at {height}");
        }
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
        assert_eq!(rect_of(&layout, "notifications", 0).0, 12.0);

        // Below the pill width the column clamps to the rail edge
        // instead of going negative (32 is the config floor).
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.width = 32;
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &full_model(), 1080.0);
        assert_eq!(rect_of(&layout, "workspaces", 0).0, 6.0);
        assert_eq!(rect_of(&layout, "clock", 0).0, 0.0);
        assert_eq!(rect_of(&layout, "notifications", 0).0, 4.0);
    }

    #[test]
    fn group_configuration_changes_the_layout() {
        let doc = profile::document().expect("preset parses");
        let mut doc = doc;
        doc.desktop.rail.groups.truncate(1);
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        // One group: no gaps to distribute, it sits at the top pad. The
        // workspaces item is the first slot (pill x + pill pad).
        assert_eq!(rect_of(&layout, "workspaces", 0), (16.0, 20.0, 28.0, 28.0));
        assert!(layout.items.iter().all(|item| item.group == 0));

        // An empty rail renders nothing and hits nothing.
        let mut doc = profile::document().expect("preset parses");
        doc.desktop.rail.groups.clear();
        let config = crate::render::BarConfig::new(doc).expect("resolves");
        let layout = layout_rail(&config, &quiet_model(), 1080.0);
        assert!(layout.items.is_empty());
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
    fn state_changes_move_the_items() {
        let config = config();
        // No workspaces: no pill, the clock leads the rail.
        let mut model = quiet_model();
        model.workspaces.clear();
        let layout = layout_rail(&config, &model, 1080.0);
        assert!(!layout.items.iter().any(|item| item.module == "workspaces"));
        assert_eq!(rect_of(&layout, "clock", 0).1, PAD);
        // A paused player hides the note (the reference's visible gate).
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
            },
            position_micros: None,
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
        });
        let layout = layout_rail(&config, &model, 1080.0);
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
        // Malformed time renders on one line instead of stacking.
        assert_eq!(clock.3, 22.0 + 19.0, "icon + one digit line");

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
        let config = config();
        let mut pixmap = tiny_skia::Pixmap::new(60, height).expect("rail canvas");
        let mut engine = crate::render::TextEngine::new();
        let layout = paint_rail(&mut pixmap, &mut engine, model, &config, 1.0);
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
}
