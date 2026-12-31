//! Software rendering for the spike bar: tiny-skia canvas + cosmic-text
//! layout, rasterized into an shm-mapped canvas.
//!
//! Visual target: the user's running quickshell config — a transparent top
//! bar with a centered island cluster (workspaces | focused app | hora·fecha)
//! in Tokyo Night colors, plus the control-center popout under the hora
//! island. Text is rasterized through FreeType with light hinting
//! (crate::raster) — the Qt/GTK methodology — with a swash fallback. This
//! module is free of Wayland code so drawing primitives, layout and hit
//! rects can be unit tested without a compositor.

use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping, SwashCache};
use tiny_skia::{Color, FilterQuality, Paint, PathBuilder, Pixmap, PixmapPaint, Transform};

use crate::audio::{self, Device};
use crate::config::{Document, ModuleKind};
use crate::icons::{self, IconPixmap};
use crate::layout::{self, IslandItem, IslandLayout, TextMeasure};
use crate::media_panel::MediaCardModel;
use crate::media;
use crate::menu::MenuTree;
use crate::notifications::{Notification, Urgency};
use crate::raster::HintedRaster;
use crate::settings::SettingsState;
use crate::theme::{self, Rgba, Theme, ThemeError};
use crate::themes;

/// F15 T3: the configurable vertical rail (the reference bar) — sections,
/// hits and the stacked clock, drawn with this module's text/icon machinery.
pub mod rail;

/// F15 T6: the tabbed dashboard drawer (the reference dashboard) — header
/// tabs, the Dashboard/Media/Performance pages and the press APIs, drawn
/// with this module's text/icon machinery inside the T5 drawer hole.
pub mod dashboard;

/// F15 T7: the controls, notifications and session panels — the pinned
/// reference `control.rs` + `side.rs` level rows, note cards and session
/// menu, with press APIs routed through the shell's existing command
/// paths, drawn with this module's text/icon machinery.
pub mod controls;

/// F15 T8: the bottom launcher page — the pinned reference `launcher.rs`
/// row list, empty state and search field, fed by the F12 catalog and
/// pressed through the existing launch/overlay paths, drawn with this
/// module's text/icon machinery inside the T5 bottom drawer box.
pub mod launcher;

/// F16 T3 (S1): the rail popouts' pages — audio (device lists + live
/// slider), active window (icon/title/app id) and tray menus, drawn as
/// the left frame strip's second page family.
pub mod popout;

/// Geometry copied from the quickshell shell.qml (logical pixels).
pub const BAR_HEIGHT: u32 = 40;
const TEXT_SIZE: f32 = 12.0;
const TEXT_LINE: f32 = 16.0;
/// Matches the Qt/fontconfig default (quickshell's font). cosmic-text's
/// fontdb does not resolve generic families via fontconfig and falls back to
/// a wider default font, which changes metrics and blurs at 12px.
const TEXT_FAMILY: &str = "Noto Sans";

/// Text metrics for one layout or draw call.
#[derive(Clone, Copy, Debug)]
pub struct TextSpec<'a> {
    pub family: &'a str,
    pub size: f32,
    pub line_height: f32,
}

impl<'a> TextSpec<'a> {
    fn from_theme(theme: &'a Theme) -> Self {
        Self {
            family: &theme.text.family,
            size: theme.text.size,
            line_height: theme.text.line_height,
        }
    }
}

/// The F0 spike's text metrics, kept for the popout (out of S5 scope).
const SPIKE_TEXT: TextSpec<'static> = TextSpec {
    family: TEXT_FAMILY,
    size: TEXT_SIZE,
    line_height: TEXT_LINE,
};

/// The bar's resolved configuration: the parsed document plus its theme.
/// The draw path lays islands out from `document` and styles them with
/// `theme`, so both always come from the same source.
#[derive(Clone, Debug)]
pub struct BarConfig {
    pub document: Document,
    pub theme: Theme,
}

impl BarConfig {
    pub fn new(document: Document) -> Result<Self, ThemeError> {
        let theme = Theme::from_document(&document)?;
        Ok(Self { document, theme })
    }
}

impl Default for BarConfig {
    fn default() -> Self {
        Self::new(theme::default_document().expect("embedded default config parses"))
            .expect("embedded default config resolves")
    }
}

/// Control-center popout geometry (shell.qml `pop` + ColumnLayout).
/// F7 S4: the month calendar block sits below the icon row.
pub const BAR_HEIGHT_POPUP: u32 = 336;
const POPUP_W: f32 = 238.0;
const POPUP_H: f32 = 278.0;
const POPUP_Y: f32 = 48.0;
const POPUP_RADIUS: f32 = 16.0;
const POPUP_MARGIN: f32 = 12.0;
const POPUP_ROW_H: f32 = 20.0;
const POPUP_ROW_SPACING: f32 = 10.0;
const PCT_COLUMN: f32 = 36.0;
const BUTTON_SIZE: f32 = 46.0;
const BUTTON_SPACING: f32 = 8.0;
/// The popout's icon row: four power actions plus the settings gear.
const POPUP_BUTTONS: usize = 5;
/// Index of the gear button in [`PopupLayout::buttons`].
pub const GEAR_BUTTON: usize = 4;
const SLIDER_MIN: f32 = 20.0;
const SLIDER_MAX: f32 = 100.0;
/// F7 S4: the month calendar appended below the icon row (display-only).
const CAL_HEADER_H: f32 = 18.0;
const CAL_ROW_H: f32 = 20.0;
const CAL_GAP: f32 = 4.0;
/// Header + weekday initials row + up to six week rows (es locale).
const CALENDAR_H: f32 = CAL_HEADER_H + CAL_GAP + CAL_ROW_H * 7.0 + CAL_GAP;
const DIAS_INICIALES: [&str; 7] = ["L", "M", "X", "J", "V", "S", "D"];
const MESES_FULL: [&str; 12] = [
    "enero", "febrero", "marzo", "abril", "mayo", "junio", "julio", "agosto",
    "septiembre", "octubre", "noviembre", "diciembre",
];

/// Reboot/power icon colors from the quickshell action model. VERBATIM on
/// dark cards, where both are legible; on light cards the draw path mixes
/// them toward the theme's ink (see [`glyph_color`]).
const REBOOT_COLOR: [u8; 4] = [224, 175, 104, 255]; // #e0af68
const POWER_COLOR: [u8; 4] = [247, 118, 142, 255]; // #f7768e

/// What the bar shows this frame; computed by main from live data.
pub struct BarModel {
    /// One chip per workspace of the bar's output.
    pub workspaces: Vec<WsChip>,
    /// The Performance tab's live machine sample (F17 T6 S8). `None`
    /// while the tab is hidden (no sampler runs) or before the first
    /// tick — the dials draw the reference's "—" no-data dash.
    pub system: Option<crate::stats::SystemStats>,
    /// Capitalized app_id of the focused window; empty hides the island.
    pub focused_app: String,
    /// The focused window's full title (F7 S3 hover swap).
    pub focused_app_title: String,
    /// Resolved app icon for the focused app; `None` = text only.
    pub focused_app_icon: Option<Pixmap>,
    /// Today as (year, month, day) — the popout's calendar (F7 S4).
    pub today: Option<(i32, u32, u32)>,
    /// Unseen notifications: the bell badge count (F9 S3).
    pub notif_unseen: u32,
    /// The notification center model while it is open (F9 T4).
    pub notif_center: Option<NotifCenterModel>,
    /// F17 T14 (S19): the toast stack the framed desktop's corner shows
    /// — the daemon's visible set, newest first. Empty unless the
    /// `[notifications]` gate is on AND a desktop frame set exists, so
    /// the model is the toast gate, everywhere the geometry reads it.
    pub toasts: Vec<controls::ToastRow>,
    /// "HH:mm"
    pub time_text: String,
    /// "lun 25 dic"
    pub date_text: String,
    /// Control-center popout state.
    pub popup_open: bool,
    /// Brightness percentage (20..=100, step 5).
    pub brightness: f32,
    /// Pointer feedback for hover borders/rings.
    pub hover_hora: bool,
    pub hover_button: Option<usize>,
    /// SNI tray icons, in display order.
    pub tray: Vec<TrayChip>,
    /// F10 S4: live audio snapshot for the speaker + mic indicators.
    pub audio: audio::AudioState,
    /// F18 T1 (S2): the aggregate battery's live snapshot. `None` =
    /// no battery (or no UPower) - the pill draws no battery icon.
    pub battery: Option<crate::power::BatteryState>,
    /// F18 T1 (S3): power-profiles-daemon's snapshot. `None` = no
    /// service - the pill draws no power-profile icon.
    pub power_profiles: Option<crate::power::ProfilesState>,
    /// F18 T2 (S4): NetworkManager's Wi-Fi snapshot. `None` = no NM or
    /// no Wi-Fi adapter - the pill draws no Wi-Fi icon.
    pub wifi: Option<crate::wifi::WifiState>,
    /// F18 T3 (S5): the Bluetooth snapshot (None = no icon).
    pub bluetooth: Option<crate::bluetooth::BtState>,
    /// F18 T2 (S4): the connect attempt's feedback for the open panel.
    pub wifi_attempt: Option<crate::wifi::AttemptState>,
    /// F18 T3 (S5): a connect/pair attempt's feedback line.
    pub bluetooth_attempt: Option<crate::bluetooth::AttemptState>,
    /// F18 T2 (S4): the password entry view while it is open (the
    /// dots-only mask precomputed; the password never reaches here).
    pub wifi_entry: Option<crate::render::popout::WifiEntryView>,
    /// F18 T5 (S6): the classic bar's open status panel — the same
    /// pages the framed desktop's popouts draw. `None` = closed; the
    /// panel draws whatever state exists at draw time, so new rows and
    /// vanished state change the page without any extra flag.
    pub status_panel: Option<StatusPanelKind>,
    /// F11 S2: tracked MPRIS players; the island shows the active one and
    /// hides while none is playing (paused players retained for T4).
    pub media: Vec<media::PlayerState>,
    /// F16 S15: the decoded cover art for the displayed player's source,
    /// shared with the loader (an `Arc` clone per frame). `None` draws the
    /// reference's folder-music fallback.
    pub media_art: Option<crate::media_panel::SharedArt>,
    /// F17 T12 S16: the Dashboard tab's weather card (Open-Meteo via the
    /// on-demand worker). `None` draws the honest no-data placeholder.
    pub weather: Option<crate::weather::Snapshot>,
    /// F17 T12 S16: the user card's real rows — distro, compositor,
    /// uptime (the F16 placeholder drew dashes for all three).
    pub user: UserInfo,
    /// F17 T12 S16: the decoded `~/.face` avatar, loaded lazily on the
    /// first dashboard open and freed when the last dashboard closes.
    /// `None` keeps the reference's initial-disc fallback.
    pub avatar: Option<crate::media_panel::SharedArt>,
    /// F17 T12 S16: the bongo cat's decoded frames, decoded lazily and
    /// freed with the avatar. `None` (disabled config, decode failure,
    /// dashboard closed) draws the name seal instead.
    pub bongo: Option<std::sync::Arc<[tiny_skia::Pixmap]>>,
    /// The frame the pace timer is showing (advanced only while the
    /// dashboard tab is visible AND media is playing).
    pub bongo_frame: usize,
    /// F17 T9 S11: the live spectrum frame from the optional cava
    /// process while a Media tab is visible and playing. `None` draws
    /// the crown's static profile (absent or dying cava).
    pub spectrum: Option<crate::spectrum::SpectrumValues>,
    /// F10 R1-1: whether the mic's snapshot went stale (event stream
    /// lost). `true` draws unknown instead of a mute we cannot back.
    pub audio_mic_stale: bool,
    /// F10: the shared audio panel model while it is open (both
    /// indicators open the same panel).
    pub audio_panel: Option<AudioPanelModel>,
    /// Per-output bar toggles: (output name, enabled) — the panel's
    /// "Monitores" section (F6).
    pub output_bars: Vec<(String, bool)>,
    /// Settings panel state; `Some` while the panel is open, so the bar grows
    /// to [`BAR_HEIGHT_SETTINGS`] and the panel draws inside the bar canvas.
    pub settings: Option<SettingsModel>,
}

impl Default for BarModel {
    fn default() -> Self {
        Self {
            workspaces: Vec::new(),
            system: None,
            weather: None,
            user: UserInfo::default(),
            avatar: None,
            bongo: None,
            bongo_frame: 0,
            focused_app: String::new(),
            focused_app_title: String::new(),
            focused_app_icon: None,
            today: None,
            notif_unseen: 0,
            notif_center: None,
            toasts: Vec::new(),
            time_text: String::new(),
            date_text: String::new(),
            popup_open: false,
            brightness: 100.0,
            hover_hora: false,
            hover_button: None,
            tray: Vec::new(),
            audio: audio::AudioState::default(),
            battery: None,
            power_profiles: None,
            wifi: None,
            bluetooth: None,
            wifi_attempt: None,
            bluetooth_attempt: None,
            wifi_entry: None,
            status_panel: None,
            media: Vec::new(),
            media_art: None,
            spectrum: None,
            audio_mic_stale: false,
            audio_panel: None,
            output_bars: Vec::new(),
            settings: None,
        }
    }
}

/// One tray icon to draw: the SNI item identity plus its icon sources.
#[derive(Clone, Debug)]
pub struct TrayChip {
    /// Matches `TrayItem::key`; routes clicks back to the item.
    pub key: String,
    /// SNI `IconPixmap` bitmaps, already decoded to straight RGBA.
    pub icon_pixmaps: Vec<IconPixmap>,
    /// SNI `IconName`, used when no pixmap is available.
    pub icon_name: String,
}

pub struct WsChip {
    pub label: String,
    pub focused: bool,
    /// Urgency dot under the label (F7 S1).
    pub urgent: bool,
}

/// Rect in logical pixels: (x, y, w, h).
pub type Rect = (f32, f32, f32, f32);

/// F17 T12: the user card's real rows (the dashboard draws the dash for
/// any empty field — nothing is invented).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UserInfo {
    /// `/etc/os-release` PRETTY_NAME (NAME fallback).
    pub distro: String,
    /// "sway" / "niri" / "Sesión" (the IPC backend's own rule).
    pub compositor: String,
    /// "up 1 hour, 23 minutes" ([`crate::sysinfo::format_uptime`]).
    pub uptime: String,
}

pub fn rect_contains(r: Rect, px: f32, py: f32) -> bool {
    px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
}

/// Hit-test layout produced by every draw; main keeps it for pointer input.
#[derive(Clone, Debug)]
pub struct BarLayout {
    pub ws_pill: Rect,
    pub app_pill: Option<Rect>,
    /// The hora·fecha island — click target for the popout.
    pub time_pill: Rect,
    /// Tray icon hit rects with the SNI item key, left to right.
    pub tray_icons: Vec<(Rect, String)>,
    /// F9: the notification bell chip — click target for the center.
    pub bell: Option<Rect>,
    /// F10: the audio indicator hit rects with their device, left to
    /// right (the panel they open lands in slice B).
    pub audio: Vec<(Rect, Device)>,
    /// F11 T4: the media island's click rects — each opens the same
    /// control center. Per-item rects (never the whole island): modules
    /// can share an island with the clock or workspaces.
    pub media: Vec<Rect>,
    /// F9: the notification center panel, when open.
    pub center: Option<CenterLayout>,
    /// F10: the shared audio panel, when open.
    pub audio_panel: Option<AudioPanelLayout>,
    /// F18 T5 (S6): the classic bar's open status panel — the card's
    /// geometry plus the page's translated hit rows, in bar-canvas
    /// coordinates like every other panel.
    pub status_panel: Option<StatusPanelLayout>,
    /// F18 T5 (S6): the laptop status icons' click rects with their
    /// slot, left to right (the panel each opens lands in slice B,
    /// routed before any island-wide hit like the audio chips).
    pub status: Vec<(Rect, rail::StatusSlot)>,
    pub popup: Option<PopupLayout>,
    /// In-bar settings panel geometry, in bar-canvas coordinates.
    pub settings: Option<SettingsLayout>,
}

#[derive(Clone, Debug)]
pub struct PopupLayout {
    pub rect: Rect,
    /// Slider groove (track) rect.
    pub groove: Rect,
    pub handle_cx: f32,
    pub handle_cy: f32,
    pub handle_r: f32,
    pub buttons: [Rect; POPUP_BUTTONS],
    /// F7 S4: the month grid below the icon row; `None` without a date.
    pub calendar: Option<CalendarLayout>,
}

/// F7 S4: one month's calendar block (display-only, no hit-testing).
#[derive(Clone, Debug)]
pub struct CalendarLayout {
    /// Total block rect inside the popout.
    pub rect: Rect,
    /// "diciembre 2026" header rect.
    pub header: Rect,
    pub label: String,
    /// Weekday initials row (L M X J V S D).
    pub weekdays: [Rect; 7],
    /// Day cells, 7 per row; `None` for leading/trailing blanks.
    pub cells: Vec<[(Rect, Option<u32>); 7]>,
    /// (row, col) of today inside `cells`.
    pub today: Option<(usize, usize)>,
}

impl PopupLayout {
    /// Slider value (20..=100, continuous) for a pointer x position. The
    /// drag follows the pointer outside the track too (clamped), with no
    /// coarse step snapping (F13 T1 S1).
    pub fn slider_value_at(&self, px: f32) -> f32 {
        let frac =
            ((px - self.groove.0) / self.groove.2).clamp(0.0, 1.0);
        SLIDER_MIN + frac * (SLIDER_MAX - SLIDER_MIN)
    }

    pub fn button_at(&self, px: f32, py: f32) -> Option<usize> {
        self.buttons.iter().position(|b| rect_contains(*b, px, py))
    }

    /// The settings gear: the fifth button of the icon row.
    #[cfg(test)]
    pub fn gear_button(&self) -> Rect {
        self.buttons[GEAR_BUTTON]
    }
}

/// Shared text machinery: cosmic-text layout + FreeType hinted raster
/// (swash as fallback for fonts FreeType cannot load from a file).
pub struct TextEngine {
    font_system: FontSystem,
    swash: SwashCache,
    db: cosmic_text::fontdb::Database,
    raster: Option<HintedRaster>,
    /// F15 T10 S4: what the CJK curation decided at construction.
    cjk_curation: CjkCuration,
    /// F15 T10 S5: the pooled text buffer `measure`/`draw_text` reset
    /// per call instead of rebuilding a Buffer every time.
    scratch: Option<Buffer>,
}

/// The only CJK family the shell's own text references: the name seal's
/// 音 (U+97F3) that the dashboard and controls pages stamp (see
/// `draw_seal` in `render/dashboard.rs` and `render/controls.rs`). Every
/// other CJK family only ever enters through shaping *fallback* for
/// arbitrary user content, and a fallback match pins the whole 16–26 MB
/// TTC mapping resident (~1.47 MiB of touched pages at idle).
const SEAL_CJK_FAMILY: &str = "Noto Serif CJK JP";

/// F15 T10 S4: what the CJK curation decided, in face counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CjkCuration {
    /// CJK-family faces present before curation.
    pub cjk_faces: usize,
    /// Faces of [`SEAL_CJK_FAMILY`] found (the subset the theme uses).
    pub seal_faces: usize,
    /// CJK-family faces still loadable after curation.
    pub kept_faces: usize,
}

/// F15 T10 S4: limits the font database's CJK faces to the glyph pages
/// the theme's own text actually uses — the seal subset
/// ([`SEAL_CJK_FAMILY`], the U+97F3 page). Any other CJK face leaves the
/// database, so its font bytes are never mapped: the pages stay out of
/// PSS and the fallback query can no longer pin a Sans CJK TTC for user
/// content that happens to carry a Han character. If the seal subset is
/// unavailable on this system, the curation degrades to fallback: every
/// CJK face stays, so the page remains renderable through whichever CJK
/// family exists instead of going tofu.
fn limit_cjk_to_theme_pages(db: &mut cosmic_text::fontdb::Database) -> CjkCuration {
    let mut cjk: Vec<cosmic_text::fontdb::ID> = Vec::new();
    let mut seal: Vec<cosmic_text::fontdb::ID> = Vec::new();
    for face in db.faces() {
        let is_cjk = face.families.iter().any(|(name, _)| name.contains("CJK"));
        if !is_cjk {
            continue;
        }
        cjk.push(face.id);
        if face.families.iter().any(|(name, _)| name == SEAL_CJK_FAMILY) {
            seal.push(face.id);
        }
    }
    if seal.is_empty() {
        // The seal subset is unavailable: degrade to fallback. Every CJK
        // face stays so the seal's glyph page (U+97F3) remains renderable
        // through whichever CJK family exists.
        return CjkCuration { cjk_faces: cjk.len(), seal_faces: 0, kept_faces: cjk.len() };
    }
    for id in &cjk {
        if !seal.contains(id) {
            db.remove_face(*id);
        }
    }
    CjkCuration { cjk_faces: cjk.len(), seal_faces: seal.len(), kept_faces: seal.len() }
}

impl TextEngine {
    pub fn new() -> Self {
        let mut font_system = FontSystem::new();
        let cjk_curation = limit_cjk_to_theme_pages(font_system.db_mut());
        let db = font_system.db().clone();
        let raster = HintedRaster::new().ok();
        Self { font_system, swash: SwashCache::new(), db, raster, cjk_curation, scratch: None }
    }

    /// F15 T10 S4: the CJK curation report (tests pin the policy).
    #[cfg(test)]
    pub(crate) fn cjk_curation(&self) -> CjkCuration {
        self.cjk_curation
    }

    /// The curated database (tests inspect which faces stay loadable).
    #[cfg(test)]
    pub(crate) fn db(&self) -> &cosmic_text::fontdb::Database {
        &self.db
    }

    /// Width of `text` laid out with `spec` at `scale` in buffer pixels.
    fn measure(&mut self, text: &str, spec: TextSpec, scale: f32) -> f32 {
        let attrs = Attrs::new().family(cosmic_text::Family::Name(spec.family));
        let metrics = Metrics::new(spec.size * scale, spec.line_height * scale);
        // F15 T10 S5: one pooled scratch buffer across calls — each
        // Buffer::new cost ~3.4 KB and ~20 allocations on the hot path.
        let buffer = self
            .scratch
            .get_or_insert_with(|| Buffer::new(&mut self.font_system, metrics));
        buffer.set_metrics(metrics);
        buffer.set_text(text, &attrs, Shaping::Basic, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer.layout_runs().next().map_or(0.0, |run| run.line_w)
    }

    /// Draws `text` with its line box starting at (`x`, `y_top`) in buffer
    /// pixels, alpha-blended over whatever is already on the canvas.
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y_top: f32,
        spec: TextSpec,
        scale: f32,
        color: [u8; 4],
    ) {
        let attrs = Attrs::new().family(cosmic_text::Family::Name(spec.family));
        let metrics = Metrics::new(spec.size * scale, spec.line_height * scale);
        // F15 T10 S5: the same pooled scratch buffer as `measure` — the
        // reset below fully replaces the previous text's shaped runs.
        let buffer = self
            .scratch
            .get_or_insert_with(|| Buffer::new(&mut self.font_system, metrics));
        buffer.set_metrics(metrics);
        buffer.set_text(text, &attrs, Shaping::Basic, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let width = pixmap.width();
        let height = pixmap.height();
        let mut canvas = pixmap.data_mut();
        let pixel_size = (spec.size * scale).round() as u32;
        for run in buffer.layout_runs() {
            // Hinted rendering snaps to integer positions: round the baseline
            // once per run, like GTK/Qt do.
            let baseline = (y_top + run.line_y).round() as i32;
            for glyph in run.glyphs {
                let px = glyph.physical((x, 0.0), 1.0).x;

                // FreeType hinted path — the quickshell/GTK methodology.
                if let (Some(raster), Some(info)) =
                    (self.raster.as_mut(), self.db.face(glyph.font_id))
                {
                    let source = match &info.source {
                        cosmic_text::fontdb::Source::File(path) => Some(path),
                        cosmic_text::fontdb::Source::SharedFile(path, _) => Some(path),
                        cosmic_text::fontdb::Source::Binary(_) => None,
                    };
                    if let Some(path) = source {
                        if let Some(g) =
                            raster.glyph(path, info.index, glyph.glyph_id, pixel_size)
                        {
                            let ox = px + g.left;
                            let oy = baseline - g.top;
                            for row in 0..g.height {
                                let py = oy + row as i32;
                                if py < 0 || py >= height as i32 {
                                    continue;
                                }
                                for col in 0..g.width {
                                    let cxx = ox + col as i32;
                                    if cxx < 0 || cxx >= width as i32 {
                                        continue;
                                    }
                                    let coverage = g.coverage[row * g.width + col] as u32;
                                    if coverage == 0 {
                                        continue;
                                    }
                                    blend_pixel(
                                        &mut canvas,
                                        (cxx as u32, py as u32),
                                        width,
                                        color,
                                        coverage,
                                    );
                                }
                            }
                            continue;
                        }
                    }
                }

                // Swash fallback (unhinted outline rendering).
                let physical = glyph.physical((x, y_top + run.line_top), 1.0);
                let Some(image) = self.swash.get_image(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };
                if image.content != cosmic_text::SwashContent::Mask {
                    continue; // color glyphs out of spike scope
                }
                let place = &image.placement;
                for row in 0..place.height {
                    let py = physical.y + place.top as i32 + row as i32;
                    if py < 0 || py >= height as i32 {
                        continue;
                    }
                    for col in 0..place.width {
                        let px = physical.x + place.left as i32 + col as i32;
                        if px < 0 || px >= width as i32 {
                            continue;
                        }
                        let coverage = image.data[(row * place.width + col) as usize] as u32;
                        if coverage == 0 {
                            continue;
                        }
                        blend_pixel(&mut canvas, (px as u32, py as u32), width, color, coverage);
                    }
                }
            }
        }
    }
}

/// [`TextMeasure`] over the render text engine: real font metrics at the
/// theme's text style. Layout works in logical pixels, so the scale is 1.
struct RenderMeasure<'a> {
    engine: &'a mut TextEngine,
    spec: TextSpec<'a>,
    scale: f32,
}

impl TextMeasure for RenderMeasure<'_> {
    fn measure(&mut self, text: &str, font_size: f32) -> f32 {
        let spec = TextSpec { size: font_size, ..self.spec };
        self.engine.measure(text, spec, self.scale)
    }
}

/// Blends one opaque-color pixel with `coverage` (0-255) over the canvas,
/// premultiplied-alpha correct.
fn blend_pixel(canvas: &mut [u8], pos: (u32, u32), width: u32, color: [u8; 4], coverage: u32) {
    let idx = ((pos.1 * width + pos.0) * 4) as usize;
    let a = coverage;
    let inv = 255 - a;
    for c in 0..3 {
        canvas[idx + c] = ((color[c] as u32 * a + canvas[idx + c] as u32 * inv) / 255) as u8;
    }
    canvas[idx + 3] = ((255 * a + canvas[idx + 3] as u32 * inv) / 255) as u8;
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    // Cubic corner constant for a circular quadrant.
    const K: f32 = 0.552_284_75;
    let k = r * K;
    let (x0, y0) = (x, y);
    let (x1, y1) = (x + w, y + h);
    let mut pb = PathBuilder::new();
    pb.move_to(x0 + r, y0);
    pb.line_to(x1 - r, y0);
    pb.cubic_to(x1 - r + k, y0, x1, y0 + r - k, x1, y0 + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x0 + r, y1);
    pb.cubic_to(x0 + r - k, y1, x0, y1 - r + k, x0, y1 - r);
    pb.line_to(x0, y0 + r);
    pb.cubic_to(x0, y0 + r - k, x0 + r - k, y0, x0 + r, y0);
    pb.close();
    pb.finish()
}

fn fill_rounded(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: [u8; 4]) {
    let Some(path) = rounded_rect(x, y, w, h, r) else { return };
    let paint = solid_paint(color);
    pixmap.fill_path(
        &path,
        &paint,
        tiny_skia::FillRule::Winding,
        tiny_skia::Transform::identity(),
        None,
    );
}

fn solid_paint(color: [u8; 4]) -> Paint<'static> {
    Paint {
        shader: tiny_skia::Shader::SolidColor(Color::from_rgba8(
            color[0], color[1], color[2], color[3],
        )),
        anti_alias: true,
        ..Paint::default()
    }
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, r);
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// Strokes a polyline with round caps/joins; points in logical pixels.
fn stroke_polyline(pixmap: &mut Pixmap, pts: &[(f32, f32)], width: f32, color: [u8; 4]) {
    if pts.len() < 2 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for p in &pts[1..] {
        pb.line_to(p.0, p.1);
    }
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        let stroke = tiny_skia::Stroke {
            width,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..tiny_skia::Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, tiny_skia::Transform::identity(), None);
    }
}

/// Strokes a circular arc (degrees, clockwise from +x axis, like canvas).
fn stroke_arc(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    r: f32,
    start_deg: f32,
    end_deg: f32,
    width: f32,
    color: [u8; 4],
) {
    let steps = (((end_deg - start_deg).abs() / 8.0).ceil() as usize).max(2);
    let pts: Vec<(f32, f32)> = (0..=steps)
        .map(|i| {
            let t = start_deg + (end_deg - start_deg) * (i as f32 / steps as f32);
            let rad = t.to_radians();
            (cx + r * rad.cos(), cy + r * rad.sin())
        })
        .collect();
    stroke_polyline(pixmap, &pts, width, color);
}

fn fill_triangle(pixmap: &mut Pixmap, pts: [(f32, f32); 3], color: [u8; 4]) {
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    pb.line_to(pts[1].0, pts[1].1);
    pb.line_to(pts[2].0, pts[2].1);
    pb.close();
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// One island pill: bg fill + 1px border (accent when hovered, per QML).
fn draw_pill(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    bg: [u8; 4],
    border: [u8; 4],
    radius: f32,
) {
    fill_rounded(pixmap, x, y, w, h, radius, border);
    fill_rounded(pixmap, x + 1.0, y + 1.0, w - 2.0, h - 2.0, radius - 1.0, bg);
}

fn rgba(color: Rgba) -> [u8; 4] {
    [color.r, color.g, color.b, color.a]
}

fn rect_tuple(rect: layout::Rect) -> Rect {
    (rect.x, rect.y, rect.width, rect.height)
}

fn clock_text(model: &BarModel) -> String {
    format!("{}  ·  {}", model.time_text, model.date_text)
}

/// Module kinds that contributed to an island, resolved through the document
/// (module ids are user-chosen, kinds are semantic). Fills the caller's
/// scratch vector (F15 T10 S5: the draw path used to build a fresh Vec per
/// island per call) and returns it borrowed.
fn island_kinds_into<'a>(
    document: &Document,
    island: &IslandLayout,
    scratch: &'a mut Vec<ModuleKind>,
) -> &'a [ModuleKind] {
    scratch.clear();
    if let Some(slot) = document.slots.get(island.slot) {
        scratch.extend(
            slot.modules
                .iter()
                .filter_map(|id| document.modules.get(id).map(|decl| decl.kind)),
        );
    }
    scratch
}

/// Runs the config-driven layout for this frame and maps its islands back to
/// the hit-test rects the bar uses (workspaces, app, clock). The popout stays
/// anchored to the clock island, exactly like the spike's time pill.
fn layout_frame(
    bar_w: f32,
    engine: &mut TextEngine,
    model: &BarModel,
    config: &BarConfig,
) -> (Vec<IslandLayout>, BarLayout) {
    let theme = &config.theme;
    let spec = TextSpec::from_theme(theme);
    let state = layout::BarState {
        workspaces: model
            .workspaces
            .iter()
            .enumerate()
            .map(|(index, chip)| layout::WorkspaceState {
                id: index as u32,
                name: Some(chip.label.clone()),
                index: chip.label.parse().unwrap_or(index as u32),
                focused: chip.focused,
                urgent: chip.urgent,
                output: String::new(),
            })
            .collect(),
        focused_app: (!model.focused_app.is_empty()).then(|| model.focused_app.clone()),
        focused_app_has_icon: model.focused_app_icon.is_some(),
        focused_app_title: model.focused_app_title.clone(),
        notif_unseen: model.notif_unseen,
        clock_text: clock_text(model),
        tray: model.tray.iter().map(|chip| chip.key.clone()).collect(),
        audio: model.audio.clone(),
        // F18 T5 (S6): the laptop snapshots the audio module mirrors
        // into the classic bar's status icons (the pill's gates).
        wifi: model.wifi.clone(),
        bluetooth: model.bluetooth.clone(),
        battery: model.battery,
        power_profiles: model.power_profiles.clone(),
        media: model.media.clone(),
        output: None,
    };

    let islands = {
        let mut measure = RenderMeasure { engine: &mut *engine, spec, scale: 1.0 };
        layout::layout_bar(&config.document, theme, &state, bar_w, &mut measure)
    };
    let islands = match islands {
        Ok(islands) => islands,
        Err(err) => {
            eprintln!("oh-shell: layout failed: {err}");
            Vec::new()
        }
    };

    let mut ws_pill = (0.0, 0.0, 0.0, 0.0);
    let mut app_pill = None;
    let mut time_pill = (0.0, 0.0, 0.0, 0.0);
    let mut tray_icons = Vec::new();
    let mut bell = None;
    let mut audio = Vec::new();
    let mut status_icons = Vec::new();
    let mut media_islands = Vec::new();
    // F15 T10 S5: one kinds scratch reused across the loop.
    let mut kinds_scratch = Vec::new();
    for island in &islands {
        let kinds = island_kinds_into(&config.document, island, &mut kinds_scratch);
        let rect = rect_tuple(island.rect);
        if kinds.contains(&ModuleKind::Workspaces) && ws_pill.2 == 0.0 {
            ws_pill = rect;
        }
        if kinds.contains(&ModuleKind::FocusedApp) && app_pill.is_none() {
            app_pill = Some(rect);
        }
        if kinds.contains(&ModuleKind::Clock) && time_pill.2 == 0.0 {
            time_pill = rect;
        }
        for item in &island.items {
            match item {
                IslandItem::Icon { rect, key } => {
                    tray_icons.push((rect_tuple(*rect), key.clone()));
                }
                IslandItem::Bell { rect } => bell = Some(rect_tuple(*rect)),
                IslandItem::Audio { rect, device } => {
                    audio.push((rect_tuple(*rect), *device));
                }
                IslandItem::Status { rect, slot } => {
                    status_icons.push((rect_tuple(*rect), *slot));
                }
                IslandItem::Media { rect, .. } => {
                    media_islands.push(rect_tuple(*rect));
                }
                _ => {}
            }
        }
    }

    let popup = if model.popup_open {
        Some(layout_popup(bar_w, engine, model, time_pill))
    } else {
        None
    };
    // The settings panel lives in this same surface, below the strip. Its
    // geometry is in bar-canvas coordinates so pointer handling needs no
    // surface-local translation.
    let settings = model
        .settings
        .as_ref()
        .map(|s| layout_settings_panel((bar_w, f32::INFINITY), &s.output_bars));

    let center = model
        .notif_center
        .as_ref()
        .map(|c| layout_notification_center((bar_w, f32::INFINITY), c.rows.len()));
    // F10: the shared audio panel, same mechanism as the center — one
    // layout per bar; only the host bar's surface actually grew. The
    // origin is the strip's configured height, so a height-changing
    // reload moves the panel with the strip.
    let audio_panel = model
        .audio_panel
        .as_ref()
        .map(|_| layout_audio_panel((bar_w, config.theme.bar_height as f32)));

    // F18 T5 (S6): the classic bar's status panel, same mechanism — one
    // layout per bar; only the host bar's surface actually grew.
    let status_panel = model
        .status_panel
        .and_then(|kind| layout_status_panel(bar_w, config.theme.bar_height as f32, model, kind));

    (
        islands,
        BarLayout {
            ws_pill,
            app_pill,
            time_pill,
            tray_icons,
            bell,
            audio,
            status: status_icons,
            media: media_islands,
            center,
            audio_panel,
            status_panel,
            popup,
            settings,
        },
    )
}

fn layout_popup(bar_w: f32, engine: &mut TextEngine, model: &BarModel, time_pill: Rect) -> PopupLayout {
    let x = (time_pill.0 + time_pill.2 / 2.0 - POPUP_W / 2.0)
        .clamp(8.0, (bar_w - POPUP_W - 8.0).max(8.0));
    let y = POPUP_Y;
    let rect = (x, y, POPUP_W, POPUP_H);

    // Row 1: "Brillo" | slider | "NN%" — margins 12, spacing 8/8, pct col 36.
    let content_y = y + POPUP_MARGIN;
    let brillo_w = engine.measure("Brillo", SPIKE_TEXT, 1.0);
    let groove_x = x + POPUP_MARGIN + brillo_w + 8.0;
    let groove_w = POPUP_W - POPUP_MARGIN * 2.0 - brillo_w - 8.0 - 8.0 - PCT_COLUMN;
    let groove_y = content_y + (POPUP_ROW_H - 4.0) / 2.0;
    let groove = (groove_x, groove_y, groove_w, 4.0);
    let frac = ((model.brightness - SLIDER_MIN) / (SLIDER_MAX - SLIDER_MIN)).clamp(0.0, 1.0);
    let handle_cx = groove_x + groove_w * frac;
    let handle_cy = groove_y + 2.0;

    // Row 2: centered circular buttons. Five buttons share the popout's
    // content width, so each one shrinks below the four-button size.
    let row2_y = content_y + POPUP_ROW_H + POPUP_ROW_SPACING;
    let available = POPUP_W - POPUP_MARGIN * 2.0;
    let size = ((available - BUTTON_SPACING * (POPUP_BUTTONS as f32 - 1.0))
        / POPUP_BUTTONS as f32)
        .min(BUTTON_SIZE);
    let total_b = size * POPUP_BUTTONS as f32 + BUTTON_SPACING * (POPUP_BUTTONS as f32 - 1.0);
    let bx = x + (POPUP_W - total_b) / 2.0;
    let buttons = core::array::from_fn(|i| {
        (bx + i as f32 * (size + BUTTON_SPACING), row2_y, size, size)
    });

    PopupLayout {
        rect,
        groove,
        handle_cx,
        handle_cy,
        handle_r: 8.0,
        buttons,
        calendar: model.today.map(|(year, month, day)| {
            layout_calendar(x, POPUP_Y + POPUP_H - CALENDAR_H, year, month, day)
        }),
    }
}

/// One month's calendar rows: leading `None` blanks for the first week's
/// gaps, then days 1..=last. Weeks start on Monday (es locale).
pub fn calendar_grid(year: i32, month: u32) -> Vec<Vec<Option<u32>>> {
    use chrono::Datelike;
    let first = chrono::NaiveDate::from_ymd_opt(year, month, 1).expect("valid month");
    let lead = first.weekday().num_days_from_monday() as usize;
    let next = if month == 12 {
        chrono::NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .expect("valid next month");
    let last = (next - chrono::Duration::days(1)).day();
    let mut days: Vec<Option<u32>> = vec![None; lead];
    days.extend((1..=last).map(Some));
    // Every row is a full week: pad the trailing row with blanks.
    days
        .chunks(7)
        .map(|chunk| {
            let mut row = chunk.to_vec();
            row.resize(7, None);
            row
        })
        .collect()
}

/// F7 S4: places the calendar block at (x, y) for the given month; `day`
/// marks today's cell.
fn layout_calendar(x: f32, y: f32, year: i32, month: u32, day: u32) -> CalendarLayout {
    let inner_w = POPUP_W - POPUP_MARGIN * 2.0;
    let cell_w = inner_w / 7.0;
    let weekdays = core::array::from_fn(|i| {
        (x + POPUP_MARGIN + i as f32 * cell_w, y + CAL_HEADER_H + CAL_GAP, cell_w, CAL_ROW_H)
    });
    let mut y_cursor = y + CAL_HEADER_H + CAL_GAP + CAL_ROW_H + CAL_GAP;
    let mut cells: Vec<[(Rect, Option<u32>); 7]> = Vec::new();
    let mut today = None;
    for (row, week) in calendar_grid(year, month).iter().enumerate() {
        let mut row_cells: [(Rect, Option<u32>); 7] =
            core::array::from_fn(|_| ((0.0, 0.0, 0.0, 0.0), None));
        for (col, d) in week.iter().enumerate() {
            row_cells[col] = (
                (x + POPUP_MARGIN + col as f32 * cell_w, y_cursor, cell_w, CAL_ROW_H),
                *d,
            );
            if *d == Some(day) {
                today = Some((row, col));
            }
        }
        cells.push(row_cells);
        y_cursor += CAL_ROW_H;
    }
    CalendarLayout {
        rect: (x + POPUP_MARGIN, y, inner_w, CALENDAR_H),
        header: (x + POPUP_MARGIN, y, inner_w, CAL_HEADER_H),
        label: format!("{} {}", MESES_FULL[month as usize - 1], year),
        weekdays,
        cells,
        today,
    }
}

/// F9: the notification center's on-panel geometry.
#[derive(Clone, Debug)]
pub struct CenterLayout {
    /// Total panel rect (bar-canvas coordinates).
    pub rect: Rect,
    /// Header row: title text left, "No molestar" + switch right.
    pub title: Rect,
    /// Footer "Limpiar todo" button; `None` with an empty history.
    pub footer: Option<Rect>,
    pub dnd_switch: Rect,
    /// Visible rows, top to bottom (click dismisses that entry).
    pub rows: Vec<Rect>,
}

/// What a pointer press inside the center means (pure, testable).
#[derive(Clone, Debug, PartialEq)]
pub enum CenterHit {
    Dnd,
    Clear,
    Row(usize),
    None,
}

pub fn center_hit(layout: &CenterLayout, x: f32, y: f32) -> CenterHit {
    if rect_contains(layout.dnd_switch, x, y) {
        return CenterHit::Dnd;
    }
    if let Some(footer) = layout.footer {
        if rect_contains(footer, x, y) {
            return CenterHit::Clear;
        }
    }
    for (index, row) in layout.rows.iter().enumerate() {
        if rect_contains(*row, x, y) {
            return CenterHit::Row(index);
        }
    }
    CenterHit::None
}

pub fn layout_notification_center(
    bounds: (f32, f32),
    row_count: usize,
) -> CenterLayout {
    let (bar_w, _bar_h) = bounds;
    let height = center_panel_height(row_count);
    let width = bar_w.min(CENTER_PANEL_W);
    let x = (bar_w - width) / 2.0;
    let y = BAR_HEIGHT as f32;
    let inner_w = width - POPUP_MARGIN * 2.0;
    let mut y_cursor = y + PANEL_SECTION_GAP;

    // Header: "Notificaciones" left, "No molestar" + switch right.
    let title = (x + POPUP_MARGIN, y_cursor, inner_w * 0.45, CENTER_HEADER_H);
    let dnd_switch = (
        x + POPUP_MARGIN + inner_w - PANEL_SWITCH_W,
        y_cursor + (CENTER_HEADER_H - PANEL_SWITCH_H) / 2.0,
        PANEL_SWITCH_W,
        PANEL_SWITCH_H,
    );
    y_cursor += CENTER_HEADER_H + 4.0;

    let visible = row_count.min(CENTER_MAX_ROWS).max(1);
    let mut rows = Vec::with_capacity(visible);
    for _ in 0..visible {
        rows.push((x + POPUP_MARGIN, y_cursor, inner_w, CENTER_ROW_H));
        y_cursor += CENTER_ROW_H;
    }

    // Footer button: only when there is something to clear.
    let footer = if row_count > 0 {
        let rect = (x + POPUP_MARGIN, y_cursor + PANEL_SECTION_GAP, inner_w, CENTER_FOOTER_H);
        y_cursor += PANEL_SECTION_GAP + CENTER_FOOTER_H;
        Some(rect)
    } else {
        None
    };

    CenterLayout {
        rect: (x, y, width, height),
        title,
        footer,
        dnd_switch,
        rows,
    }
}

/// Panel max width (the bar spans the output; a centered 420px panel
/// reads better than a full-width one).
const CENTER_PANEL_W: f32 = 420.0;

/// F7: the focused-app label mode lives in the module (`show_title`) —
/// icon-only by default, page title when enabled. No hover swap.
pub fn draw_bar(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    config: &BarConfig,
    scale: f32,
) -> BarLayout {
    let s = scale;
    let theme = &config.theme;
    let spec = TextSpec::from_theme(theme);
    let (islands, layout) =
        layout_frame(pixmap.width() as f32 / s, engine, model, config);
    // F15 T10 S5: one kinds scratch reused across the island loop.
    let mut kinds_scratch = Vec::new();

    for island in &islands {
        let hovered =
            island_kinds_into(&config.document, island, &mut kinds_scratch)
                .contains(&ModuleKind::Clock)
                && model.hover_hora;
        let border = if hovered { rgba(theme.accent) } else { rgba(island.border) };
        draw_pill(
            pixmap,
            island.rect.x * s,
            island.rect.y * s,
            island.rect.width * s,
            island.rect.height * s,
            rgba(island.bg),
            border,
            island.radius * s,
        );
        if island_kinds_into(&config.document, island, &mut kinds_scratch)
            .contains(&ModuleKind::FocusedApp)
        {
            if let Some(icon) = &model.focused_app_icon {
                // F7: with text the icon sits in the reserved slot before
                // it; icon-only pills CENTER the icon. F10: both anchors
                // are module-local — the focused-app region from the
                // layout — so island-mates (the audio chips) are never
                // overlaid. Standalone islands have region == island, so
                // the old centered placement is preserved exactly.
                let has_text = island
                    .items
                    .iter()
                    .any(|item| matches!(item, IslandItem::Text { .. }));
                let anchor = island
                    .module_rects
                    .iter()
                    .find(|(id, _)| {
                        config
                            .document
                            .modules
                            .get(id)
                            .is_some_and(|decl| decl.kind == ModuleKind::FocusedApp)
                    })
                    .map(|(_, region)| *region)
                    .unwrap_or(island.rect);
                let icon_x = if has_text {
                    anchor.x + theme.island.text_padding
                } else {
                    anchor.x + (anchor.width - layout::APP_ICON_DRAW) / 2.0
                };
                let icon_rect = layout::Rect::new(
                    icon_x,
                    island.rect.y + (island.rect.height - layout::APP_ICON_DRAW) / 2.0,
                    layout::APP_ICON_DRAW,
                    layout::APP_ICON_DRAW,
                );
                draw_icon(pixmap, icon, icon_rect, s);
            }
        }
        for item in &island.items {
            match item {
                IslandItem::Chip { rect, label, bg, fg, urgent, .. } => {
                    if let Some(bg) = bg {
                        fill_rounded(
                            pixmap,
                            rect.x * s,
                            rect.y * s,
                            rect.width * s,
                            rect.height * s,
                            theme.chip.radius * s,
                            rgba(*bg),
                        );
                    }
                    let label_w = engine.measure(label, spec, s);
                    let tx = (rect.x + (rect.width - label_w) / 2.0) * s;
                    let ty = (rect.y + (rect.height - spec.line_height) / 2.0) * s;
                    engine.draw_text(pixmap, label, tx, ty, spec, s, rgba(*fg));
                    if *urgent {
                        // F7 S1: attention dot centered under the label.
                        fill_circle(
                            pixmap,
                            (rect.x + rect.width / 2.0) * s,
                            (rect.y + rect.height - 3.5) * s,
                            2.0 * s,
                            rgba(theme.urgent),
                        );
                    }
                }
                IslandItem::Text { rect, text, color } => {
                    engine.draw_text(pixmap, text, rect.x * s, rect.y * s, spec, s, rgba(*color));
                }
                // F11 T4: the media island's text draws exactly like a
                // plain text item; the dedicated kind only gives the bar
                // its per-item click rect (opens the control center).
                IslandItem::Media { rect, text, color } => {
                    engine.draw_text(pixmap, text, rect.x * s, rect.y * s, spec, s, rgba(*color));
                }
                IslandItem::Bell { rect } => {
                    // F9: bell glyph centered in its chip + unseen badge.
                    let cx = (rect.x + rect.width / 2.0) * s;
                    let cy = (rect.y + rect.height / 2.0) * s;
                    draw_bell_icon(pixmap, cx, cy, s, rgba(theme.fg));
                    if model.notif_unseen > 0 {
                        let count = if model.notif_unseen > 9 {
                            "9+".to_string()
                        } else {
                            model.notif_unseen.to_string()
                        };
                        let br = 7.0 * s;
                        let bcx = (rect.x + rect.width) * s - 2.0 * s;
                        let bcy = rect.y * s + 2.0 * s;
                        fill_circle(pixmap, bcx, bcy, br, rgba(theme.urgent));
                        let tw = engine.measure(&count, SPIKE_TEXT, 1.0);
                        engine.draw_text(
                            pixmap,
                            &count,
                            (bcx - tw / 2.0) * s,
                            (bcy - spec.line_height as f32 / 2.0) * s,
                            SPIKE_TEXT,
                            s,
                            rgba(theme.bg),
                        );
                    }
                }
                IslandItem::Icon { rect, key } => {
                    let Some(chip) = model.tray.iter().find(|chip| chip.key == *key) else {
                        continue;
                    };
                    let size_hint = (rect.width.min(rect.height) * s).round().max(1.0) as u32;
                    let Some(icon) =
                        icons::resolve(&chip.icon_pixmaps, &chip.icon_name, size_hint)
                    else {
                        continue;
                    };
                    draw_icon(pixmap, &icon, *rect, s);
                }
                IslandItem::Status { rect, slot } => {
                    // F18 T5 (S6): the classic bar's status icons draw
                    // the rail pill's exact glyphs from the same live
                    // snapshots (an item only exists while its state
                    // does, so the glyph always draws real state).
                    let cx = (rect.x + rect.width / 2.0) * s;
                    let cy = (rect.y + rect.height / 2.0) * s;
                    match slot {
                        rail::StatusSlot::Wifi => {
                            let Some(wifi) = model.wifi.as_ref() else { continue };
                            let connected = wifi
                                .networks
                                .iter()
                                .find(|network| network.connected)
                                .map(|network| crate::wifi::signal_bars(network.strength))
                                .unwrap_or(0);
                            let bars = if wifi.enabled { connected.max(1).min(4) } else { 0 };
                            let color = if wifi.enabled { rgba(theme.fg) } else { dimmed(theme.fg) };
                            rail::draw_wifi_icon(pixmap, cx, cy, s, color, rgba(theme.card), bars);
                        }
                        rail::StatusSlot::Bluetooth => {
                            let Some(bluetooth) = model.bluetooth.as_ref() else { continue };
                            let color = if bluetooth.powered { rgba(theme.fg) } else { dimmed(theme.fg) };
                            rail::draw_bluetooth_icon(pixmap, cx, cy, s, color);
                        }
                        rail::StatusSlot::Battery => {
                            let Some(battery) = model.battery else { continue };
                            let fraction = (battery.percentage / 100.0).clamp(0.0, 1.0) as f32;
                            rail::draw_battery_icon(
                                pixmap,
                                cx,
                                cy,
                                s,
                                rgba(theme.fg),
                                rgba(theme.card),
                                rgba(theme.accent),
                                fraction,
                                battery.charging == crate::power::ChargeState::Charging,
                            );
                        }
                        rail::StatusSlot::PowerProfile => {
                            let Some(profiles) = model.power_profiles.as_ref() else { continue };
                            rail::draw_power_profile_icon(
                                pixmap,
                                cx,
                                cy,
                                s,
                                rgba(theme.fg),
                                &profiles.active,
                            );
                        }
                        // The speaker and mic draw through the audio
                        // items; a pill slot here has no island item.
                        rail::StatusSlot::Speaker | rail::StatusSlot::Mic => {}
                    }
                }
                IslandItem::Audio { rect, device } => {
                    // F10 S4: the two live indicators — speaker and mic
                    // glyphs, muted slash, unavailable drawn dimmed.
                    let device_state = match device {
                        Device::Output => &model.audio.output,
                        Device::Mic => &model.audio.mic,
                    };
                    // F10 R1-1: after a stream loss the mic's mute state
                    // is unverified — drawing the stale slash would
                    // promise a privacy we cannot back. The glyph dims
                    // and loses the slash until the next snapshot (same
                    // convention as unavailable: the shape stays, the
                    // contrast goes).
                    let mic_stale = *device == Device::Mic && model.audio_mic_stale;
                    let cx = (rect.x + rect.width / 2.0) * s;
                    let cy = (rect.y + rect.height / 2.0) * s;
                    let color = if device_state.available && !mic_stale {
                        rgba(theme.fg)
                    } else {
                        dimmed(theme.fg)
                    };
                    match device {
                        Device::Output => draw_speaker_icon(
                            pixmap,
                            cx,
                            cy,
                            s,
                            color,
                            device_state.volume,
                            device_state.muted,
                        ),
                        Device::Mic => {
                            let muted = if mic_stale { false } else { device_state.muted };
                            draw_mic_icon(pixmap, cx, cy, s, color, muted)
                        }
                    }
                }
            }
        }
    }

    // --- popout: still the F0 control center, now with the calendar (S4) ---
    // F14 T1: styled from the ACTIVE theme — the old fixed Tokyo Night
    // palette painted a dark popout on a light paper bar.
    if let Some(popup) = layout.popup.clone() {
        draw_popup(pixmap, engine, model, popup, theme, s);
    }
    if let (Some(panel), Some(settings)) = (layout.settings.as_ref(), model.settings.as_ref()) {
        draw_settings_panel(pixmap, engine, panel, settings, theme, s);
    }
    if let (Some(center_layout), Some(center)) =
        (layout.center.clone(), model.notif_center.as_ref())
    {
        draw_notification_center(pixmap, engine, center, &center_layout, theme, s);
    }
    if let (Some(panel_layout), Some(panel)) =
        (layout.audio_panel.clone(), model.audio_panel.as_ref())
    {
        draw_audio_panel(pixmap, engine, model, panel, &panel_layout, theme, s);
    }
    // F18 T5 (S6): the classic bar's status panel — the desktop
    // popouts' own pages (Wi-Fi / Bluetooth / power), composited onto
    // the audio panel's card so the two mechanisms stay one look.
    if let Some(panel_layout) = layout.status_panel.clone() {
        if let Some(content) = status_panel_content(model, panel_layout.kind) {
            draw_status_panel(pixmap, engine, model, &content, &panel_layout, config, s);
        }
    }

    layout
}

/// Draws a resolved tray icon scaled to fit `rect` (logical pixels) and
/// centered in it. SNI icons come at arbitrary sizes, so the scale is the
/// smaller of the two axis ratios and the aspect ratio is preserved.
fn draw_icon(pixmap: &mut Pixmap, icon: &Pixmap, rect: layout::Rect, s: f32) {
    let (x, y) = (rect.x * s, rect.y * s);
    let (w, h) = (rect.width * s, rect.height * s);
    let scale = (w / icon.width() as f32).min(h / icon.height() as f32);
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    let dx = x + (w - icon.width() as f32 * scale) / 2.0;
    let dy = y + (h - icon.height() as f32 * scale) / 2.0;
    let paint = PixmapPaint {
        quality: FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    // tiny_skia fills the source-sized rect and applies `transform` to both the
    // rect and the pattern, so the scale and the centering translate go into
    // one transform anchored at the origin.
    let transform = Transform::from_translate(dx, dy).pre_scale(scale, scale);
    pixmap.draw_pixmap(0, 0, icon.as_ref(), &paint, transform, None);
}

/// Banner width in logical pixels: 280px of text plus 12px padding each side.
pub const BANNER_WIDTH: f32 = 304.0;
/// Upper bound used to size the banner shm pool.
pub const BANNER_MAX_HEIGHT: u32 = 256;
const BANNER_PADDING: f32 = 12.0;
const BANNER_ICON: f32 = 24.0;
const BANNER_GAP: f32 = 8.0;
const BANNER_TEXT_WIDTH: f32 = 280.0;
const BANNER_RADIUS: f32 = 12.0;

/// Geometry of one banner frame, produced before drawing so the caller can
/// size its layer surface.
#[derive(Clone, Debug, PartialEq)]
pub struct BannerLayout {
    pub width: u32,
    pub height: u32,
    /// Icon box in logical pixels, when an icon name is available.
    pub icon: Option<Rect>,
    /// Wrapped summary lines.
    pub summary: Vec<String>,
    /// Wrapped body lines.
    pub body: Vec<String>,
    pub summary_origin: (f32, f32),
    pub body_origin: (f32, f32),
}

/// Wraps `text` to `max_width`, honouring explicit newlines and hard-splitting
/// a single word that cannot fit.
pub(crate) fn wrap_text(
    engine: &mut TextEngine,
    text: &str,
    max_width: f32,
    spec: TextSpec,
    scale: f32,
) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if engine.measure(&candidate, spec, scale) <= max_width {
                line = candidate;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            if engine.measure(word, spec, scale) <= max_width {
                line = word.to_string();
                continue;
            }
            // A single word wider than the banner: split it by characters.
            let mut chunk = String::new();
            for ch in word.chars() {
                let mut candidate = chunk.clone();
                candidate.push(ch);
                if !chunk.is_empty() && engine.measure(&candidate, spec, scale) > max_width {
                    lines.push(std::mem::take(&mut chunk));
                }
                chunk.push(ch);
            }
            line = chunk;
        }
        lines.push(line);
    }
    lines
}

/// Computes the banner size and wrapped text for `notification`.
pub fn banner_layout(
    engine: &mut TextEngine,
    notification: &Notification,
    theme: &Theme,
) -> BannerLayout {
    let spec = TextSpec::from_theme(theme);
    let has_icon = !notification.icon_name().is_empty();
    let summary_width = if has_icon {
        BANNER_TEXT_WIDTH - BANNER_ICON - BANNER_GAP
    } else {
        BANNER_TEXT_WIDTH
    };
    let summary = wrap_text(engine, &notification.summary, summary_width, spec, 1.0);
    let body = if notification.body.trim().is_empty() {
        Vec::new()
    } else {
        wrap_text(engine, &notification.body, BANNER_TEXT_WIDTH, spec, 1.0)
    };

    let line = theme.text.line_height;
    let summary_height = summary.len() as f32 * line;
    let row_height = summary_height.max(if has_icon { BANNER_ICON } else { 0.0 });
    let body_height = if body.is_empty() {
        0.0
    } else {
        4.0 + body.len() as f32 * line
    };
    let height = BANNER_PADDING * 2.0 + row_height + body_height;

    let icon = has_icon.then(|| {
        (
            BANNER_PADDING,
            BANNER_PADDING + (row_height - BANNER_ICON) / 2.0,
            BANNER_ICON,
            BANNER_ICON,
        )
    });
    let summary_x = BANNER_PADDING + if has_icon { BANNER_ICON + BANNER_GAP } else { 0.0 };
    let summary_y = BANNER_PADDING + (row_height - summary_height) / 2.0;
    let body_y = BANNER_PADDING + row_height + if body.is_empty() { 0.0 } else { 4.0 };

    BannerLayout {
        width: BANNER_WIDTH as u32,
        height: height.ceil() as u32,
        icon,
        summary,
        body,
        summary_origin: (summary_x, summary_y),
        body_origin: (BANNER_PADDING, body_y),
    }
}

/// Draws the notification banner on a transparent canvas (top-right layer
/// surface). Returns the layout used, so the caller can hit-test if needed.
pub fn draw_banner(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    notification: &Notification,
    theme: &Theme,
    scale: f32,
) -> BannerLayout {
    let s = scale;
    let layout = banner_layout(engine, notification, theme);
    let spec = TextSpec::from_theme(theme);
    let width = layout.width as f32 * s;
    let height = layout.height as f32 * s;
    let border = match notification.urgency {
        Urgency::Critical => rgba(theme.accent),
        _ => rgba(theme.hover),
    };
    fill_rounded(pixmap, 0.0, 0.0, width, height, BANNER_RADIUS * s, border);
    fill_rounded(
        pixmap,
        s,
        s,
        width - 2.0 * s,
        height - 2.0 * s,
        (BANNER_RADIUS - 1.0) * s,
        rgba(theme.bg),
    );

    if let Some((x, y, w, h)) = layout.icon {
        if let Some(icon) = icons::resolve(&[], notification.icon_name(), (BANNER_ICON * s) as u32) {
            draw_icon(pixmap, &icon, layout::Rect::new(x, y, w, h), s);
        }
    }

    for (i, line) in layout.summary.iter().enumerate() {
        let y = layout.summary_origin.1 + i as f32 * theme.text.line_height;
        engine.draw_text(
            pixmap,
            line,
            layout.summary_origin.0 * s,
            y * s,
            spec,
            s,
            rgba(theme.accent),
        );
    }
    for (i, line) in layout.body.iter().enumerate() {
        let y = layout.body_origin.1 + i as f32 * theme.text.line_height;
        engine.draw_text(
            pixmap,
            line,
            layout.body_origin.0 * s,
            y * s,
            spec,
            s,
            rgba(theme.fg),
        );
    }
    layout
}

fn draw_popup(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    popup: PopupLayout,
    theme: &Theme,
    s: f32,
) {
    let (px, py, pw, ph) = popup.rect;
    fill_rounded(pixmap, px * s, py * s, pw * s, ph * s, POPUP_RADIUS * s, rgba(theme.hover));
    fill_rounded(
        pixmap,
        (px + 1.0) * s,
        (py + 1.0) * s,
        (pw - 2.0) * s,
        (ph - 2.0) * s,
        (POPUP_RADIUS - 1.0) * s,
        rgba(theme.bg),
    );

    // Row 1: Brillo | slider | NN%
    let text_y = (py + POPUP_MARGIN + 2.0) * s;
    engine.draw_text(pixmap, "Brillo", (px + POPUP_MARGIN) * s, text_y, SPIKE_TEXT, s, rgba(theme.fg));

    let (gx, gy, gw, gh) = popup.groove;
    fill_rounded(pixmap, gx * s, gy * s, gw * s, gh * s, 2.0 * s, rgba(theme.hover));
    let frac = ((model.brightness - SLIDER_MIN) / (SLIDER_MAX - SLIDER_MIN)).clamp(0.0, 1.0);
    if frac > 0.0 {
        fill_rounded(pixmap, gx * s, gy * s, gw * frac * s, gh * s, 2.0 * s, rgba(theme.accent));
    }
    fill_circle(pixmap, popup.handle_cx * s, popup.handle_cy * s, popup.handle_r * s, rgba(theme.fg));

    let pct = format!("{:.0}%", model.brightness);
    let pct_x = px + pw - POPUP_MARGIN - PCT_COLUMN;
    engine.draw_text(pixmap, &pct, pct_x * s, text_y, SPIKE_TEXT, s, rgba(theme.fg));

    // Row 2: power buttons + the settings gear. The chips are the theme's
    // raised card surface (hover stays reserved for pointer feedback); the
    // reboot/power glyphs mix toward the ink when the card is light.
    let icons: [[u8; 4]; POPUP_BUTTONS] = [
        rgba(theme.fg),
        rgba(theme.fg),
        glyph_color(REBOOT_COLOR, theme),
        glyph_color(POWER_COLOR, theme),
        rgba(theme.fg),
    ];
    for (i, (bx, by, bw, bh)) in popup.buttons.into_iter().enumerate() {
        let cx = (bx + bw / 2.0) * s;
        let cy = (by + bh / 2.0) * s;
        let r = (bw / 2.0 - 1.0) * s;
        fill_circle(pixmap, cx, cy, r, rgba(theme.card));
        if model.hover_button == Some(i) {
            stroke_circle_outline(pixmap, cx, cy, r - 0.5 * s, 1.0 * s, rgba(theme.accent));
        }
        if i == GEAR_BUTTON {
            draw_gear_icon(pixmap, cx, cy, s, icons[i]);
        } else {
            draw_power_icon(pixmap, i, cx, cy, s, icons[i], rgba(theme.card));
        }
    }

    // F7 S4: the month calendar (display-only).
    if let Some(cal) = &popup.calendar {
        let hw = engine.measure(&cal.label, SPIKE_TEXT, 1.0);
        engine.draw_text(
            pixmap,
            &cal.label,
            (cal.header.0 + (cal.header.2 - hw) / 2.0) * s,
            cal.header.1 * s,
            SPIKE_TEXT,
            s,
            rgba(theme.fg),
        );
        for (i, r) in cal.weekdays.iter().enumerate() {
            let w = engine.measure(DIAS_INICIALES[i], SPIKE_TEXT, 1.0);
            engine.draw_text(
                pixmap,
                DIAS_INICIALES[i],
                (r.0 + (r.2 - w) / 2.0) * s,
                r.1 * s,
                SPIKE_TEXT,
                s,
                // Secondary ink: the hover fill would vanish on light
                // surfaces (F14 contrast).
                rgba(theme.muted),
            );
        }
        for (row, week) in cal.cells.iter().enumerate() {
            for (col, (r, d)) in week.iter().enumerate() {
                let Some(d) = d else { continue };
                let text = d.to_string();
                let tw = engine.measure(&text, SPIKE_TEXT, 1.0);
                let color = if cal.today == Some((row, col)) { rgba(theme.accent) } else { rgba(theme.fg) };
                engine.draw_text(
                    pixmap,
                    &text,
                    (r.0 + (r.2 - tw) / 2.0) * s,
                    r.1 * s,
                    SPIKE_TEXT,
                    s,
                    color,
                );
            }
        }
    }
}

fn stroke_circle_outline(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, width: f32, color: [u8; 4]) {
    stroke_arc(pixmap, cx, cy, r, 0.0, 360.0, width, color);
}

/// Ports the quickshell Canvas icon drawings (2.2 round strokes).
fn draw_power_icon(
    pixmap: &mut Pixmap,
    index: usize,
    cx: f32,
    cy: f32,
    s: f32,
    color: [u8; 4],
    cutout: [u8; 4],
) {
    let w = 2.2 * s;
    match index {
        0 => {
            // logout: door bracket + horizontal arrow line
            stroke_polyline(
                pixmap,
                &[
                    ((cx - 3.0) * s, (cy - 8.0) * s),
                    ((cx - 8.0) * s, (cy - 8.0) * s),
                    ((cx - 8.0) * s, (cy + 8.0) * s),
                    ((cx - 3.0) * s, (cy + 8.0) * s),
                ],
                w,
                color,
            );
            stroke_polyline(
                pixmap,
                &[((cx - 2.0) * s, cy * s), ((cx + 8.0) * s, cy * s)],
                w,
                color,
            );
        }
        1 => {
            // moon: filled circle with a cutout circle (crescent)
            fill_circle(pixmap, cx, cy, 9.0 * s, color);
            fill_circle(pixmap, (cx + 4.0) * s, (cy - 3.0) * s, 7.5 * s, cutout);
        }
        2 => {
            // reboot: 306° arc + filled arrowhead triangle
            stroke_arc(
                pixmap,
                cx,
                cy,
                8.0 * s,
                (1.5 * std::f32::consts::PI).to_degrees() + 34.38,
                (1.5 * std::f32::consts::PI).to_degrees() + 360.0 - 34.38,
                w,
                color,
            );
            fill_triangle(
                pixmap,
                [
                    ((cx + 9.0) * s, (cy - 9.0) * s),
                    ((cx + 3.5) * s, (cy - 8.0) * s),
                    ((cx + 7.0) * s, (cy - 3.0) * s),
                ],
                color,
            );
        }
        _ => {
            // power: arc with a top gap + vertical line
            stroke_arc(
                pixmap,
                cx,
                (cy + 2.0) * s,
                8.0 * s,
                (1.5 * std::f32::consts::PI).to_degrees() + 34.38,
                (1.5 * std::f32::consts::PI).to_degrees() + 360.0 - 34.38,
                w,
                color,
            );
            stroke_polyline(
                pixmap,
                &[((cx) * s, (cy - 10.0) * s), ((cx) * s, (cy - 1.0) * s)],
                w,
                color,
            );
        }
    }
}

/// The settings gear, in the same 2.2px round-stroke style as the power
/// icons: eight teeth around a stroked ring with a hub.
/// F9: the notification center — header (title + No molestar switch),
/// history rows (summary + detail · time) and a Limpiar footer.
fn draw_notification_center(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    model: &NotifCenterModel,
    layout: &CenterLayout,
    theme: &Theme,
    s: f32,
) {
    let spec = TextSpec::from_theme(theme);
    let (rx, ry, rw, rh) = layout.rect;
    draw_pill(pixmap, rx * s, ry * s, rw * s, rh * s, rgba(theme.bg), rgba(theme.hover), POPUP_RADIUS * s);

    // Header: title + "No molestar" + switch.
    engine.draw_text(
        pixmap,
        "Notificaciones",
        layout.title.0 * s,
        (layout.title.1 + (CENTER_HEADER_H - spec.line_height) / 2.0) * s,
        spec,
        s,
        rgba(theme.accent),
    );
    let label = "No molestar";
    let lw = engine.measure(label, spec, 1.0);
    let lx = layout.dnd_switch.0 - 8.0 - lw;
    let ly = layout.dnd_switch.1 + (PANEL_SWITCH_H - spec.line_height) / 2.0;
    engine.draw_text(pixmap, label, lx * s, ly * s, spec, s, rgba(theme.fg));
    // Switch: rounded track + knob (on = accent, knob right). The knob
    // rides the accent fill, so it draws in on_accent (F14: ink-on-ink
    // would vanish on light accents).
    let (sx, sy, sw, sh) = layout.dnd_switch;
    fill_rounded(pixmap, sx * s, sy * s, sw * s, sh * s, sh * s / 2.0, rgba(if model.dnd { theme.accent } else { theme.hover }));
    let knob_x = if model.dnd { sx + sw - sh / 2.0 } else { sx + sh / 2.0 };
    fill_circle(
        pixmap,
        knob_x * s,
        (sy + sh / 2.0) * s,
        (sh / 2.0 - 2.0) * s,
        rgba(if model.dnd { theme.on_accent } else { theme.fg }),
    );

    // Rows (or the empty state).
    if model.rows.is_empty() {
        let row = layout.rows[0];
        let text = "Sin notificaciones";
        let tw = engine.measure(text, spec, 1.0);
        engine.draw_text(
            pixmap,
            text,
            (row.0 + (row.2 - tw) / 2.0) * s,
            (row.1 + (row.3 - spec.line_height) / 2.0) * s,
            spec,
            s,
            rgba(theme.muted),
        );
    }
    for (row_rect, row) in layout.rows.iter().zip(&model.rows) {
        // Line 1: summary + relative time right-aligned.
        engine.draw_text(pixmap, &row.summary, row_rect.0 * s, row_rect.1 * s, spec, s, rgba(theme.fg));
        let ww = engine.measure(&row.when, spec, 1.0);
        engine.draw_text(
            pixmap,
            &row.when,
            (row_rect.0 + row_rect.2 - ww) * s,
            row_rect.1 * s,
            spec,
            s,
            rgba(theme.muted),
        );
        // Line 2: app · body snippet (dim).
        engine.draw_text(
            pixmap,
            &row.detail,
            row_rect.0 * s,
            (row_rect.1 + 17.0) * s,
            spec,
            s,
            rgba(theme.muted),
        );
        // Separator.
        stroke_polyline(
            pixmap,
            &[(row_rect.0 * s, (row_rect.1 + row_rect.3) * s), ((row_rect.0 + row_rect.2) * s, (row_rect.1 + row_rect.3) * s)],
            1.0 * s,
            rgba(theme.hover),
        );
    }

    // Footer: Limpiar todo (a centered text button row).
    if let Some(footer) = layout.footer {
        let text = "Limpiar todo";
        let tw = engine.measure(text, spec, 1.0);
        engine.draw_text(
            pixmap,
            text,
            (footer.0 + (footer.2 - tw) / 2.0) * s,
            (footer.1 + (footer.3 - spec.line_height) / 2.0) * s,
            spec,
            s,
            rgba(theme.accent),
        );
    }
}

/// F9: a bell glyph (dome + rim + clapper), 2.2 round strokes like the
/// popup action icons; centered on (cx, cy) at ~16px.
fn draw_bell_icon(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    let w = 2.0 * s;
    // Dome: top half circle around a virtual center above the midpoint.
    stroke_arc(pixmap, cx, cy + 1.0 * s, 5.5 * s, 180.0, 360.0, w, color);
    // Sides down to the rim.
    stroke_polyline(
        pixmap,
        &[((cx - 5.5) * s, (cy + 1.0) * s), ((cx - 5.5) * s, (cy + 3.5) * s)],
        w,
        color,
    );
    stroke_polyline(
        pixmap,
        &[((cx + 5.5) * s, (cy + 1.0) * s), ((cx + 5.5) * s, (cy + 3.5) * s)],
        w,
        color,
    );
    // Rim.
    stroke_polyline(
        pixmap,
        &[((cx - 7.5) * s, (cy + 3.5) * s), ((cx + 7.5) * s, (cy + 3.5) * s)],
        w,
        color,
    );
    // Clapper.
    fill_circle(pixmap, cx, (cy + 6.5) * s, 1.8 * s, color);
}

/// F10: audio indicators draw at ~40% alpha while a device is unavailable
/// (missing `wpctl`, PipeWire down, unreadable output): the glyph keeps its
/// shape so the slot never looks empty, it only loses contrast.
fn dimmed(color: Rgba) -> [u8; 4] {
    rgba(Rgba { a: 96, ..color })
}

/// F10: speaker glyph — driver box + right-facing cone; the sound waves
/// track volume (none at 0% or muted, one below half, two at half or
/// more). Muted replaces the waves with a diagonal slash.
fn draw_speaker_icon(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    s: f32,
    color: [u8; 4],
    volume: Option<f64>,
    muted: bool,
) {
    let w = 2.0 * s;
    // Driver box, then the cone facing right.
    fill_rounded(pixmap, cx - 7.0 * s, cy - 3.5 * s, 3.5 * s, 7.0 * s, 1.2 * s, color);
    stroke_polyline(
        pixmap,
        &[(cx - 3.5 * s, cy - 3.5 * s), (cx - 0.5 * s, cy - 6.5 * s)],
        w,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx - 3.5 * s, cy + 3.5 * s), (cx - 0.5 * s, cy + 6.5 * s)],
        w,
        color,
    );
    stroke_polyline(
        pixmap,
        &[(cx - 0.5 * s, cy - 6.5 * s), (cx - 0.5 * s, cy + 6.5 * s)],
        w,
        color,
    );
    if muted {
        stroke_polyline(
            pixmap,
            &[(cx - 7.0 * s, cy - 7.0 * s), (cx + 7.0 * s, cy + 7.0 * s)],
            2.2 * s,
            color,
        );
        return;
    }
    // Waves fan out right of the cone mouth, scaled with volume.
    let waves = match volume.unwrap_or(0.0) {
        v if v <= 0.0 => 0,
        v if v < 0.5 => 1,
        _ => 2,
    };
    let mouth_cx = cx - 0.5 * s;
    if waves >= 1 {
        stroke_arc(pixmap, mouth_cx, cy, 3.5 * s, -50.0, 50.0, w, color);
    }
    if waves >= 2 {
        stroke_arc(pixmap, mouth_cx, cy, 6.5 * s, -50.0, 50.0, w, color);
    }
}

/// F10: microphone glyph — capsule, cradle arc, stem and base; muted
/// draws a diagonal slash across it. Mic volume is not surfaced on the
/// chip (only the speaker waves carry it), mirroring the backend's
/// per-device independence.
fn draw_mic_icon(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4], muted: bool) {
    let w = 2.0 * s;
    // Capsule.
    fill_rounded(pixmap, cx - 2.0 * s, cy - 7.0 * s, 4.0 * s, 8.0 * s, 2.0 * s, color);
    // Cradle (bottom half arc), stem and base.
    stroke_arc(pixmap, cx, cy + 0.5 * s, 4.5 * s, 0.0, 180.0, w, color);
    stroke_polyline(pixmap, &[(cx, cy + 5.0 * s), (cx, cy + 7.0 * s)], w, color);
    stroke_polyline(
        pixmap,
        &[(cx - 3.5 * s, cy + 7.0 * s), (cx + 3.5 * s, cy + 7.0 * s)],
        w,
        color,
    );
    if muted {
        stroke_polyline(
            pixmap,
            &[(cx - 7.0 * s, cy - 7.0 * s), (cx + 7.0 * s, cy + 7.0 * s)],
            2.2 * s,
            color,
        );
    }
}

/// The eight-tooth gear (the bar popout's settings button and the F17
/// desktop rail's settings slot share it).
pub(crate) fn draw_gear_icon(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    let width = 2.2 * s;
    for i in 0..8 {
        let angle = i as f32 * std::f32::consts::FRAC_PI_4;
        let (sin, cos) = angle.sin_cos();
        stroke_polyline(
            pixmap,
            &[
                (cx + cos * 6.0 * s, cy + sin * 6.0 * s),
                (cx + cos * 9.0 * s, cy + sin * 9.0 * s),
            ],
            width,
            color,
        );
    }
    stroke_arc(pixmap, cx, cy, 6.0 * s, 0.0, 360.0, width, color);
    stroke_arc(pixmap, cx, cy, 2.5 * s, 0.0, 360.0, width, color);
}

// --- tray menu popup (F3 T4) ---

/// Height of one tray-menu row, in logical pixels.
pub const MENU_ROW_HEIGHT: f32 = 22.0;
const MENU_PADDING: f32 = 6.0;
const MENU_TEXT_PADDING: f32 = 10.0;
/// Extra left offset per nesting level.
const MENU_INDENT: f32 = 14.0;
const MENU_MIN_WIDTH: f32 = 120.0;
const MENU_RADIUS: f32 = 8.0;
const MENU_ROW_RADIUS: f32 = 4.0;
/// Gap kept between the menu and the output edges when clamping.
const MENU_MARGIN: f32 = 4.0;
/// Room reserved at the right of a submenu row for its arrow.
const MENU_ARROW: f32 = 14.0;

/// One visible tray-menu entry, before it is placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuEntry {
    pub id: u32,
    pub label: String,
    pub enabled: bool,
    /// The entry has children, rendered indented right below it.
    pub submenu: bool,
    /// 0 for top-level entries, 1 for submenu children.
    pub depth: usize,
}

/// One rendered tray-menu row with its hit rectangle.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuRow {
    /// Hit rect in menu-local logical pixels.
    pub rect: Rect,
    /// Left edge of the label, already indented by `depth`.
    pub text_x: f32,
    pub id: u32,
    pub label: String,
    pub enabled: bool,
    pub submenu: bool,
    pub depth: usize,
}

/// Geometry of the tray-menu popup: where the surface goes and one hit rect
/// per rendered row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuLayout {
    /// Surface position in output coordinates, already clamped to the output.
    pub origin: (f32, f32),
    /// Surface size in logical pixels; the popup surface is exactly this big.
    pub size: (f32, f32),
    /// Rows in menu-local coordinates.
    pub rows: Vec<MenuRow>,
}

impl MenuLayout {
    /// The row under a menu-local pointer position.
    pub fn row_at(&self, px: f32, py: f32) -> Option<&MenuRow> {
        self.rows.iter().find(|row| rect_contains(row.rect, px, py))
    }

    /// The row with DBusMenu item id `id` (asserted by tests).
    #[cfg(test)]
    pub fn row(&self, id: u32) -> Option<&MenuRow> {
        self.rows.iter().find(|row| row.id == id)
    }
}

/// Flattens a tray menu into the entries v1 renders.
///
/// Top-level entries come first; a submenu's children follow it indented one
/// level (S3 v1 renders exactly one nesting level). Separators (no label, no
/// children) are skipped: v1 draws no separator lines.
pub fn visible_menu_entries(tree: &MenuTree) -> Vec<MenuEntry> {
    fn entry(node: &MenuTree, depth: usize) -> MenuEntry {
        // A runaway label would stretch the popup wider than the output;
        // menus never legitimately need more than a line.
        const MAX_LABEL_CHARS: usize = 120;
        let mut label = node.label.clone();
        if label.chars().count() > MAX_LABEL_CHARS {
            label = label.chars().take(MAX_LABEL_CHARS).collect::<String>() + "…";
        }
        MenuEntry {
            id: node.id,
            label,
            enabled: node.enabled,
            submenu: node.opens_submenu(),
            depth,
        }
    }
    fn separator(node: &MenuTree) -> bool {
        node.label.is_empty() && node.children.is_empty()
    }

    let mut entries = Vec::new();
    for child in &tree.children {
        if separator(child) {
            continue;
        }
        entries.push(entry(child, 0));
        if child.opens_submenu() {
            for grandchild in &child.children {
                if separator(grandchild) {
                    continue;
                }
                entries.push(entry(grandchild, 1));
            }
        }
    }
    entries
}

/// Lays out the tray menu near `origin` (the click point) and clamps it inside
/// `bounds` (the output size in logical pixels).
pub fn layout_menu(
    engine: &mut TextEngine,
    tree: &MenuTree,
    origin: (f32, f32),
    bounds: (f32, f32),
    theme: &Theme,
) -> MenuLayout {
    let spec = TextSpec::from_theme(theme);
    let entries = visible_menu_entries(tree);

    let mut width = MENU_MIN_WIDTH;
    for entry in &entries {
        let arrow = if entry.submenu { MENU_ARROW } else { 0.0 };
        let text = engine.measure(&entry.label, spec, 1.0);
        let row_width =
            MENU_TEXT_PADDING * 2.0 + MENU_INDENT * entry.depth as f32 + text + arrow;
        width = width.max(row_width);
    }
    // Never wider than the output (minus the clamp margin on both sides).
    let max_width = (bounds.0 - MENU_MARGIN * 2.0).max(1.0);
    width = width.min(max_width).max(MENU_MIN_WIDTH.min(max_width));
    // The surface anchors TOP|LEFT at the origin: never request more than
    // fits from there, or the compositor clamps the configure and the
    // layout no longer matches what we asked to draw.
    let fits_from_origin = (bounds.0 - origin.0 - MENU_MARGIN).max(1.0);
    width = width.min(fits_from_origin.max(MENU_MIN_WIDTH.min(fits_from_origin)));
    let height = MENU_PADDING * 2.0 + entries.len() as f32 * MENU_ROW_HEIGHT;

    let x = origin.0.clamp(0.0, (bounds.0 - width - MENU_MARGIN).max(0.0));
    let y = origin.1.clamp(0.0, (bounds.1 - height - MENU_MARGIN).max(0.0));

    let rows = entries
        .into_iter()
        .enumerate()
        .map(|(i, entry)| MenuRow {
            rect: (
                MENU_PADDING,
                MENU_PADDING + i as f32 * MENU_ROW_HEIGHT,
                width - MENU_PADDING * 2.0,
                MENU_ROW_HEIGHT,
            ),
            text_x: MENU_PADDING + MENU_TEXT_PADDING + MENU_INDENT * entry.depth as f32,
            id: entry.id,
            label: entry.label,
            enabled: entry.enabled,
            submenu: entry.submenu,
            depth: entry.depth,
        })
        .collect();

    MenuLayout { origin: (x, y), size: (width, height), rows }
}

/// Draws the tray menu on a transparent canvas exactly `layout.size` big.
///
/// Enabled rows use the foreground token, disabled rows a dimmed foreground,
/// the hovered enabled row the hover token, and submenu arrows the accent.
pub fn draw_menu(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    layout: &MenuLayout,
    hover: Option<u32>,
    theme: &Theme,
    scale: f32,
) {
    let s = scale;
    let (w, h) = (layout.size.0 * s, layout.size.1 * s);
    fill_rounded(pixmap, 0.0, 0.0, w, h, MENU_RADIUS * s, rgba(theme.hover));
    fill_rounded(
        pixmap,
        s,
        s,
        w - 2.0 * s,
        h - 2.0 * s,
        (MENU_RADIUS - 1.0) * s,
        rgba(theme.bg),
    );

    let spec = TextSpec::from_theme(theme);
    let dimmed = mix(rgba(theme.fg), rgba(theme.bg), 0.45);
    for row in &layout.rows {
        let hovered = row.enabled && hover == Some(row.id);
        if hovered {
            fill_rounded(
                pixmap,
                row.rect.0 * s,
                row.rect.1 * s,
                row.rect.2 * s,
                (row.rect.3 - 2.0) * s,
                MENU_ROW_RADIUS * s,
                rgba(theme.hover),
            );
        }
        let color = if row.enabled { rgba(theme.fg) } else { dimmed };
        let ty = row.rect.1 + (MENU_ROW_HEIGHT - spec.line_height) / 2.0;
        engine.draw_text(pixmap, &row.label, row.text_x * s, ty * s, spec, s, color);
        if row.submenu {
            let arrow = "\u{203a}";
            let arrow_w = engine.measure(arrow, spec, s);
            let ax = row.rect.0 + row.rect.2 - MENU_TEXT_PADDING - arrow_w;
            let color = if row.enabled { rgba(theme.accent) } else { dimmed };
            engine.draw_text(pixmap, arrow, ax, ty * s, spec, s, color);
        }
    }
}

// --- settings panel (F4 T3) ---

/// Requested panel size in logical pixels; the layout clamps it to the
/// output so the surface never asks for more than the compositor can show.
pub const SETTINGS_PANEL_WIDTH: f32 = 360.0;
pub const SETTINGS_PANEL_HEIGHT: f32 = 552.0;

/// Total panel height with the "Monitores" section for `output_count`
/// connected outputs (F6): the fixed v1 panel plus one toggle row per
/// output and its section header. F17 T2 added the "Estilo" lead row
/// and F17 T12 the "Gato bongo" row; the swatch/toggle metrics above
/// were trimmed so the panel still fits a 720px screen with two
/// outputs (the `t2_panel_fits_a_720px_screen_with_outputs` bound).
pub fn settings_panel_height(output_count: usize) -> f32 {
    let monitores = if output_count == 0 {
        0.0
    } else {
        PANEL_HEADER_HEIGHT
            + PANEL_HEADER_GAP
            + output_count as f32 * PANEL_TOGGLE_HEIGHT
            + (output_count as f32 - 1.0) * PANEL_TOGGLE_GAP
    };
    SETTINGS_PANEL_HEIGHT + PANEL_STYLE_ROW + monitores
}

/// The "Estilo" selector row's slice (F17 T2): one toggle row + gap.
const PANEL_STYLE_ROW: f32 = PANEL_TOGGLE_HEIGHT + PANEL_TOGGLE_GAP;

/// Height the bar surface must grow to when the settings panel opens
/// (the panel renders inside the bar canvas).
pub fn settings_surface_height(output_count: usize) -> u32 {
    BAR_HEIGHT + settings_panel_height(output_count) as u32
}
/// Bar canvas height while the panel is open: the strip plus the panel.
pub const BAR_HEIGHT_SETTINGS: u32 = BAR_HEIGHT + SETTINGS_PANEL_HEIGHT as u32;
/// Gap kept between the panel and the output edges when clamping.
const PANEL_MARGIN: f32 = 8.0;
const PANEL_PADDING: f32 = 16.0;
const PANEL_RADIUS: f32 = 14.0;
const PANEL_SECTION_GAP: f32 = 12.0;
const PANEL_HEADER_HEIGHT: f32 = 18.0;
const PANEL_HEADER_GAP: f32 = 8.0;
const PANEL_SWATCH_COLUMNS: usize = 2;
const PANEL_SWATCH_GAP: f32 = 8.0;
/// F17 T12: 36→30 — one toggle row (the bongo cat) joined the
/// Comportamiento section, and the pinned 720px/two-outputs budget had
/// zero headroom (the panel bottom landed on exactly 720). The reclaimed
/// 24px (4 rows) plus the toggle-gap trim below keep the whole sheet
/// inside the same bound; a 30px chip still carries its dots and label.
const PANEL_SWATCH_HEIGHT: f32 = 30.0;
const PANEL_SWATCH_RADIUS: f32 = 8.0;
/// F17 T12: 24→22 (track up 16→14) — the last of the 720px-budget
/// reclamation that paid for the "Gato bongo" row (7 rows × 2px).
const PANEL_SLIDER_HEIGHT: f32 = 22.0;
const PANEL_SLIDER_GAP: f32 = 0.0;
const PANEL_SLIDER_TRACK_Y: f32 = 14.0;
const PANEL_SLIDER_TRACK_H: f32 = 4.0;
const PANEL_SLIDER_THUMB_R: f32 = 7.0;

/// Dedicated compact panel text metrics (T2 verifier fix): panel rows are
/// tighter than the bar's, so the theme's line_height — user-scalable to
/// 24 for banner typography — must not resize panel labels. With a 14px
/// line box the 12px label/value ink ends above the track groove at
/// y+16 in every slider row, at every theme setting.
const SETTINGS_TEXT_LINE: f32 = 14.0;
const PANEL_TOGGLE_HEIGHT: f32 = 30.0;
/// F17 T12: 6→4 — part of the 720px-budget reclamation that paid for
/// the "Gato bongo" row (2px × the 5 behavior gaps + the Monitores
/// gaps across two outputs).
const PANEL_TOGGLE_GAP: f32 = 4.0;
const PANEL_SWITCH_W: f32 = 40.0;
const PANEL_SWITCH_H: f32 = 20.0;

/// Pending-edit arrays in main.rs are sized by these counts: adding a
/// control must not require touching main.rs (the F7 ClickSwitch panic —
/// a hardcoded [Option; 2] indexed [2] on the first panel open).
pub const SLIDER_COUNT: usize = SliderControl::ALL.len();
pub const TOGGLE_COUNT: usize = ToggleControl::ALL.len();

/// One slider of the "Apariencia" section: where it writes and its range.
///
/// F14 T2 adds the shape (pill radius), spacing (chip gap) and typography
/// (line height) controls alongside the v1 four: they write the same
/// `[tokens]` keys the theme reads, so a drag repaints the real bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliderControl {
    BarHeight,
    TrayIconSize,
    FontSize,
    PillRadius,
    ChipGap,
    LineHeight,
    BarGap,
}

impl SliderControl {
    /// Display order: bar height, tray icon, typography (size + line
    /// height), shape (pill radius) and spacing (chip gap, bar gap).
    pub const ALL: [SliderControl; 7] = [
        SliderControl::BarHeight,
        SliderControl::TrayIconSize,
        SliderControl::FontSize,
        SliderControl::LineHeight,
        SliderControl::PillRadius,
        SliderControl::ChipGap,
        SliderControl::BarGap,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SliderControl::BarHeight => "Altura de la barra",
            SliderControl::TrayIconSize => "Ícono del tray",
            SliderControl::FontSize => "Tamaño de fuente",
            SliderControl::LineHeight => "Altura de línea",
            SliderControl::PillRadius => "Redondeo de islas",
            SliderControl::ChipGap => "Espacio entre chips",
            SliderControl::BarGap => "Separación",
        }
    }

    /// Config table written by [`crate::settings::set_number`].
    pub fn table(self) -> &'static str {
        match self {
            SliderControl::BarHeight | SliderControl::BarGap => "bar",
            SliderControl::TrayIconSize => "module.tray",
            SliderControl::FontSize
            | SliderControl::PillRadius
            | SliderControl::ChipGap
            | SliderControl::LineHeight => "tokens",
        }
    }

    /// Config key written by [`crate::settings::set_number`].
    pub fn key(self) -> &'static str {
        match self {
            SliderControl::BarHeight => "height",
            SliderControl::TrayIconSize => "icon_size",
            SliderControl::FontSize => "font_size",
            SliderControl::PillRadius => "pill_radius",
            SliderControl::ChipGap => "chip_gap",
            SliderControl::LineHeight => "line_height",
            SliderControl::BarGap => "gap",
        }
    }

    /// Inclusive range of the slider (S6 + F14 T2).
    pub fn range(self) -> (f32, f32) {
        match self {
            SliderControl::BarHeight => (32.0, 64.0),
            SliderControl::TrayIconSize => (12.0, 28.0),
            SliderControl::FontSize => (10.0, 16.0),
            // Line box ≥ the 10px minimum font: readable at both ends.
            SliderControl::LineHeight => (10.0, 24.0),
            // 0 = square islands; 15 = the full-height pill default.
            SliderControl::PillRadius => (0.0, 15.0),
            SliderControl::ChipGap => (0.0, 12.0),
            SliderControl::BarGap => (4.0, 20.0),
        }
    }

    /// The control's current value in `state`.
    pub fn value(self, state: &SettingsState) -> f32 {
        match self {
            SliderControl::BarHeight => state.bar_height as f32,
            SliderControl::TrayIconSize => state.tray_icon_size as f32,
            SliderControl::FontSize => state.font_size as f32,
            SliderControl::PillRadius => state.pill_radius as f32,
            SliderControl::ChipGap => state.chip_gap as f32,
            SliderControl::LineHeight => state.line_height as f32,
            SliderControl::BarGap => state.bar_gap as f32,
        }
    }

    /// Writes the control's value into a view state (never into the running
    /// `BarConfig`: the panel only edits the config file).
    pub fn set(self, state: &mut SettingsState, value: f32) {
        let value = value.clamp(self.range().0, self.range().1) as f64;
        match self {
            SliderControl::BarHeight => state.bar_height = value,
            SliderControl::TrayIconSize => state.tray_icon_size = value,
            SliderControl::FontSize => state.font_size = value,
            SliderControl::PillRadius => state.pill_radius = value,
            SliderControl::ChipGap => state.chip_gap = value,
            SliderControl::LineHeight => state.line_height = value,
            SliderControl::BarGap => state.bar_gap = value,
        }
    }
}

/// One toggle of the "Comportamiento" section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleControl {
    Notifications,
    TrayMenu,
    /// F7 S2: whether workspace chips switch on click.
    ClickSwitch,
    /// F7: always show the focused window's page title (vs icon-only).
    ShowTitle,
    /// F17 T12 (S16): the media card's bongo cat. SECOND-TO-LAST so the
    /// rows rendered before it keep their historical indices.
    BongoCat,
    /// F17 T2 (S3): the "Estilo" selector — the framed Caelestia desktop
    /// vs the classic bar. It renders as the Comportamiento section's LEAD
    /// row and writes through the preset-aware writer
    /// [`crate::settings::set_desktop_enabled`], never plain `set_bool`:
    /// turning on must splice the real Caelestia layout, not a bare flag.
    /// LAST in `ALL`: the rows rendered before it keep their historical
    /// indices.
    DesktopStyle,
}

impl ToggleControl {
    pub const ALL: [ToggleControl; 6] = [
        ToggleControl::Notifications,
        ToggleControl::TrayMenu,
        ToggleControl::ClickSwitch,
        ToggleControl::ShowTitle,
        ToggleControl::BongoCat,
        ToggleControl::DesktopStyle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ToggleControl::Notifications => "Notificaciones",
            ToggleControl::TrayMenu => "Menú del tray",
            ToggleControl::ClickSwitch => "Cambio por click",
            ToggleControl::ShowTitle => "Título de la página",
            ToggleControl::BongoCat => "Gato bongo",
            ToggleControl::DesktopStyle => "Estilo: Escritorio Caelestia",
        }
    }

    /// Config table written for this control. `DesktopStyle` goes through
    /// [`crate::settings::set_desktop_enabled`] instead of `set_bool`; the
    /// ("desktop", "enabled") pair still names what it owns.
    pub fn table(self) -> &'static str {
        match self {
            ToggleControl::Notifications => "notifications",
            ToggleControl::TrayMenu => "module.tray",
            ToggleControl::ClickSwitch => "behavior",
            ToggleControl::ShowTitle => "module.focused_app",
            ToggleControl::BongoCat => "dashboard",
            ToggleControl::DesktopStyle => "desktop",
        }
    }

    /// Config key written by [`crate::settings::set_bool`].
    pub fn key(self) -> &'static str {
        match self {
            ToggleControl::Notifications => "enabled",
            ToggleControl::TrayMenu => "menu",
            ToggleControl::ClickSwitch => "workspace_click_switch",
            ToggleControl::ShowTitle => "show_title",
            ToggleControl::BongoCat => "bongo_cat",
            ToggleControl::DesktopStyle => "enabled",
        }
    }

    pub fn value(self, state: &SettingsState) -> bool {
        match self {
            ToggleControl::Notifications => state.notifications_enabled,
            ToggleControl::TrayMenu => state.tray_menu,
            ToggleControl::ClickSwitch => state.workspace_click_switch,
            ToggleControl::ShowTitle => state.show_title,
            ToggleControl::BongoCat => state.bongo_cat,
            ToggleControl::DesktopStyle => state.desktop_enabled,
        }
    }

    pub fn set(self, state: &mut SettingsState, value: bool) {
        match self {
            ToggleControl::Notifications => state.notifications_enabled = value,
            ToggleControl::TrayMenu => state.tray_menu = value,
            ToggleControl::ClickSwitch => state.workspace_click_switch = value,
            ToggleControl::ShowTitle => state.show_title = value,
            ToggleControl::BongoCat => state.bongo_cat = value,
            ToggleControl::DesktopStyle => state.desktop_enabled = value,
        }
    }
}

/// Everything the panel draws: the displayed values (running config merged
/// with not-yet-applied edits) and the selected theme preset.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsModel {
    pub state: SettingsState,
    pub selected_theme: Option<usize>,
    /// Preset the pointer hovers over (F14): the chip draws a hover ring
    /// so the grid has real pointer feedback, distinct from the selected
    /// preset's accent ring.
    pub hover_swatch: Option<usize>,
    /// Per-output bar toggles: (output name, enabled).
    pub output_bars: Vec<(String, bool)>,
}

/// One row of the notification center (F9): precomputed display strings.
#[derive(Clone, Debug, PartialEq)]
pub struct CenterRow {
    pub summary: String,
    /// "app · body-snippet" dim line.
    pub detail: String,
    /// Relative time ("ahora", "hace 2 min"), right-aligned.
    pub when: String,
}

/// F9: the notification center model, present while it is open.
#[derive(Clone, Debug, PartialEq)]
pub struct NotifCenterModel {
    pub dnd: bool,
    pub rows: Vec<CenterRow>,
}

/// F9 geometry: header + up to six 36px rows + a footer button when
/// there is anything to clear (history shows the most recent; older
/// entries stay in memory).
pub const CENTER_HEADER_H: f32 = 30.0;
pub const CENTER_ROW_H: f32 = 36.0;
pub const CENTER_FOOTER_H: f32 = 30.0;
pub const CENTER_MAX_ROWS: usize = 6;

pub fn center_panel_height(row_count: usize) -> f32 {
    let rows = row_count.min(CENTER_MAX_ROWS);
    let mut height =
        PANEL_SECTION_GAP + CENTER_HEADER_H + 4.0 + rows.max(1) as f32 * CENTER_ROW_H;
    if rows > 0 {
        height += PANEL_SECTION_GAP + CENTER_FOOTER_H;
    }
    height + PANEL_SECTION_GAP
}

pub fn center_surface_height(row_count: usize) -> u32 {
    BAR_HEIGHT + center_panel_height(row_count) as u32
}

// --- F10 slice B: the shared audio panel ---

/// Panel width: the notification center's centered-panel mechanism with a
/// narrower canvas (three control rows vs six history rows).
const AUDIO_PANEL_W: f32 = 320.0;
/// Fixed panel height: header + volume row + two mute rows + the always
/// reserved status line + the media card, with the section gaps. Fixed on
/// purpose: a write-failure line must never resize the surface
/// mid-failure, and T4's card reserves its geometry the same way — the
/// card's PRESENCE varies with the displayed player, the surface never
/// does.
const AUDIO_PANEL_H: f32 = 290.0;
const AUDIO_ROW_H: f32 = 30.0;
const AUDIO_SLIDER_ROW_H: f32 = 32.0;
const AUDIO_SLIDER_HANDLE_R: f32 = 7.0;
/// Percentage label column at the volume row's right end.
const AUDIO_PCT_W: f32 = 40.0;
const AUDIO_STATUS_H: f32 = 18.0;
/// F11 T4: the media card — artwork square + title/artists column, then
/// the three transport buttons (previous · play/pause · next).
const MEDIA_ART: f32 = 56.0;
const MEDIA_BTN_W: f32 = 64.0;
const MEDIA_BTN_H: f32 = 30.0;
const MEDIA_BTN_GAP: f32 = 16.0;

/// F10: the shared audio panel model, present while it is open. The audio
/// state itself travels in [`BarModel::audio`]; this carries the panel's
/// UI-local bookkeeping only.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPanelModel {
    /// Slider value the user is dragging: the drawn volume follows the
    /// pointer live, and exactly one `SetVolume` command commits it when
    /// the drag ends at the panel's edge — one gesture, one `wpctl` spawn.
    pub slider_drag: Option<f64>,
    /// Transient write-failure line; the forced resync snapshot the
    /// backend emits after the failure clears it, so it never outlives
    /// its cause.
    pub status: Option<String>,
    /// F11 T4 (verification): the media card's transport-failure line.
    /// Separate state from [`Self::status`]: when present it takes the
    /// reserved row (the newest transport outcome wins), and media state
    /// events clear only this one — never the audio line.
    pub media_status: Option<String>,
    /// F11 T4: the media card exactly as this frame renders it — the
    /// player snapshot commands target (identity + owner verbatim, L6)
    /// plus whatever artwork has loaded. `None` = the placeholder draws.
    pub media: Option<MediaCardModel>,
}

/// F10: the audio panel's geometry, laid out exactly like the
/// notification center: centered under the strip, drawn inside the host
/// bar's grown surface (bar-canvas coordinates).
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPanelLayout {
    /// Total panel rect.
    pub rect: Rect,
    /// "Audio" header row.
    pub title: Rect,
    /// Volume row: drag band (easier to grab than the 4px groove) and
    /// the percentage label region.
    pub groove: Rect,
    pub pct: Rect,
    /// "Silenciar salida" row and its switch (on = muted).
    pub mute_output: Rect,
    pub mute_output_switch: Rect,
    /// "Silenciar micrófono" row and its switch (on = muted).
    pub mute_mic: Rect,
    pub mute_mic_switch: Rect,
    /// Write-failure status line (always reserved; empty draws nothing).
    pub status: Rect,
    /// F11 T4: the media card — artwork square, title/artists column and
    /// the three transport buttons. Reserved unconditionally (fixed
    /// surface), drawn live only while a card is displayed.
    pub artwork: Rect,
    pub media_title: Rect,
    pub media_artists: Rect,
    pub btn_previous: Rect,
    pub btn_play: Rect,
    pub btn_next: Rect,
}

/// What a pointer press inside the audio panel means (pure, testable).
#[derive(Clone, Debug, PartialEq)]
pub enum AudioPanelHit {
    Slider,
    MuteOutput,
    MuteMic,
    /// F11 T4: the media card's transport buttons.
    MediaPrevious,
    MediaPlayPause,
    MediaNext,
    None,
}

pub fn audio_panel_hit(layout: &AudioPanelLayout, x: f32, y: f32) -> AudioPanelHit {
    // The groove's drag band (easier to grab than the 4px track), then
    // the rows, then nothing — exactly the center's purity contract.
    let (gx, gy, gw, gh) = layout.groove;
    let band = AUDIO_SLIDER_HANDLE_R + 4.0;
    if x >= gx - band && x <= gx + gw + band && y >= gy - band && y <= gy + gh + band {
        return AudioPanelHit::Slider;
    }
    if rect_contains(layout.mute_output, x, y) {
        return AudioPanelHit::MuteOutput;
    }
    if rect_contains(layout.mute_mic, x, y) {
        return AudioPanelHit::MuteMic;
    }
    // F11 T4: the card's buttons; artwork, title and artists are
    // display-only.
    if rect_contains(layout.btn_previous, x, y) {
        return AudioPanelHit::MediaPrevious;
    }
    if rect_contains(layout.btn_play, x, y) {
        return AudioPanelHit::MediaPlayPause;
    }
    if rect_contains(layout.btn_next, x, y) {
        return AudioPanelHit::MediaNext;
    }
    AudioPanelHit::None
}

pub fn layout_audio_panel(bounds: (f32, f32)) -> AudioPanelLayout {
    let (bar_w, bar_h) = bounds;
    let width = bar_w.min(AUDIO_PANEL_W);
    let x = (bar_w - width) / 2.0;
    // The panel starts at the strip's height, whatever the config made it:
    // origin and surface height track the same value (verifier advisory).
    let y = bar_h;
    let inner_w = width - POPUP_MARGIN * 2.0;
    let px = x + POPUP_MARGIN;
    let mut y_cursor = y + PANEL_SECTION_GAP;

    // Header: "Audio".
    let title = (px, y_cursor, inner_w * 0.45, CENTER_HEADER_H);
    y_cursor += CENTER_HEADER_H + 4.0;

    // Volume row: groove left, percentage label right.
    let groove = (
        px,
        y_cursor + (AUDIO_SLIDER_ROW_H - 4.0) / 2.0,
        inner_w - AUDIO_PCT_W - 8.0,
        4.0,
    );
    let pct = (px + inner_w - AUDIO_PCT_W, y_cursor + 7.0, AUDIO_PCT_W, AUDIO_STATUS_H);
    y_cursor += AUDIO_SLIDER_ROW_H + 6.0;

    // Mute rows: whole-row targets, switch at the right edge.
    let switch_x = px + inner_w - PANEL_SWITCH_W;
    let mute_output = (px, y_cursor, inner_w, AUDIO_ROW_H);
    let mute_output_switch = (
        switch_x,
        y_cursor + (AUDIO_ROW_H - PANEL_SWITCH_H) / 2.0,
        PANEL_SWITCH_W,
        PANEL_SWITCH_H,
    );
    y_cursor += AUDIO_ROW_H + 6.0;
    let mute_mic = (px, y_cursor, inner_w, AUDIO_ROW_H);
    let mute_mic_switch = (
        switch_x,
        y_cursor + (AUDIO_ROW_H - PANEL_SWITCH_H) / 2.0,
        PANEL_SWITCH_W,
        PANEL_SWITCH_H,
    );
    y_cursor += AUDIO_ROW_H;

    // The status line is always reserved (a fixed surface height, no
    // reconfigure mid-failure); empty draws nothing.
    let status = (px, y_cursor + 6.0, inner_w, AUDIO_STATUS_H);

    // F11 T4: the media card, reserved like the status line — fixed
    // geometry the card's presence cannot change (the F10 convention).
    y_cursor += AUDIO_STATUS_H + PANEL_SECTION_GAP;
    let artwork = (px, y_cursor, MEDIA_ART, MEDIA_ART);
    let media_text_w = inner_w - MEDIA_ART - 10.0;
    let media_title = (px + MEDIA_ART + 10.0, y_cursor + 4.0, media_text_w, 20.0);
    let media_artists = (px + MEDIA_ART + 10.0, y_cursor + 28.0, media_text_w, 20.0);
    y_cursor += MEDIA_ART + 6.0;
    let btn_total = MEDIA_BTN_W * 3.0 + MEDIA_BTN_GAP * 2.0;
    let btn_x = px + (inner_w - btn_total) / 2.0;
    let btn_previous = (btn_x, y_cursor, MEDIA_BTN_W, MEDIA_BTN_H);
    let btn_play = (btn_x + MEDIA_BTN_W + MEDIA_BTN_GAP, y_cursor, MEDIA_BTN_W, MEDIA_BTN_H);
    let btn_next = (
        btn_x + (MEDIA_BTN_W + MEDIA_BTN_GAP) * 2.0,
        y_cursor,
        MEDIA_BTN_W,
        MEDIA_BTN_H,
    );

    AudioPanelLayout {
        rect: (x, y, width, AUDIO_PANEL_H),
        title,
        groove,
        pct,
        mute_output,
        mute_output_switch,
        mute_mic,
        mute_mic_switch,
        status,
        artwork,
        media_title,
        media_artists,
        btn_previous,
        btn_play,
        btn_next,
    }
}

/// Height the bar surface grows to while the audio panel is open (the
/// strip plus the panel, like the notification center). Parameterized by
/// the strip height: a height-changing reload must re-sync both the
/// surface and the panel origin together (verifier advisory).
pub fn audio_panel_surface_height(bar_height: u32) -> u32 {
    bar_height + AUDIO_PANEL_H as u32
}

// --- F18 T5 (S6): the classic bar's status panel -------------------------

/// Which status panel the classic bar hosts (the desktop popouts'
/// Wi-Fi, Bluetooth and power pages; audio keeps its own panel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusPanelKind {
    Wifi,
    Bluetooth,
    Power,
}

/// The classic bar status panel's geometry: the audio panel's card
/// wrapped around a popout page, in bar-canvas coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct StatusPanelLayout {
    /// Which panel this is (the press routing's key).
    pub kind: StatusPanelKind,
    /// Total card rect, bar-canvas coordinates.
    pub rect: (f32, f32, f32, f32),
    /// The page's origin inside the card (page-local hits translate
    /// by it; the page itself paints at this origin).
    pub page_origin: (f32, f32),
    /// The page's measured size (the surface height's source).
    pub page_size: (f32, f32),
    /// The page's hit rows, already translated to bar-canvas coords.
    pub rows: Vec<crate::render::popout::PopoutRow>,
}

/// The panel page the model's current state draws, mirroring the
/// desktop's `popout_content` arms exactly (the same pages, the same
/// suppressions: a state that vanished suppresses its page instead of
/// drawing an empty box). `None` = draw nothing (the host still owns a
/// grown surface until the wiring notices and closes).
pub fn status_panel_content(model: &BarModel, kind: StatusPanelKind) -> Option<crate::render::popout::Content> {
    match kind {
        StatusPanelKind::Power => {
            (model.battery.is_some() || model.power_profiles.is_some()).then(|| {
                crate::render::popout::Content::Power {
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
                }
            })
        }
        StatusPanelKind::Wifi => {
            model.wifi.is_some().then(|| crate::render::popout::Content::Wifi {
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
        StatusPanelKind::Bluetooth => model
            .bluetooth
            .as_ref()
            .map(|state| crate::render::popout::Content::Bluetooth {
                state: state.clone(),
                attempt: model.bluetooth_attempt.clone(),
            }),
    }
}

/// The page's box at `bar_w`: the audio panel's card (theme paper,
/// hover border, POPUP_RADIUS) wrapped around the page with one
/// POPUP_MARGIN on every side, top under the strip, centered
/// horizontally, never wider than the bar. Pure.
fn status_panel_card_box(
    bar_w: f32,
    bar_h: f32,
    page: (f32, f32),
) -> ((f32, f32, f32, f32), (f32, f32)) {
    let width = (bar_w - 2.0 * POPUP_MARGIN).min(page.0 + 2.0 * POPUP_MARGIN);
    let x = (bar_w - width) / 2.0;
    let y = bar_h + PANEL_SECTION_GAP;
    let page_origin = (
        x + (width - page.0) / 2.0,
        y + POPUP_MARGIN,
    );
    let rect = (x, y, width, page.1 + 2.0 * POPUP_MARGIN);
    (rect, page_origin)
}

/// The panel's layout for one frame: the card box plus the page's hit
/// rows translated to bar-canvas coordinates (the pages' convention:
/// the caller routes presses off the PUBLISHED layout, never a
/// re-measure).
pub fn layout_status_panel(
    bar_w: f32,
    bar_h: f32,
    model: &BarModel,
    kind: StatusPanelKind,
) -> Option<StatusPanelLayout> {
    let content = status_panel_content(model, kind)?;
    let page = crate::render::popout::page_size(&content);
    let (rect, page_origin) = status_panel_card_box(bar_w, bar_h, page);
    let layout = crate::render::popout::layout_popout(&content);
    Some(StatusPanelLayout {
        kind,
        rect,
        page_origin,
        page_size: page,
        rows: layout
            .rows
            .into_iter()
            .map(|row| crate::render::popout::PopoutRow {
                rect: (
                    row.rect.0 + page_origin.0,
                    row.rect.1 + page_origin.1,
                    row.rect.2,
                    row.rect.3,
                ),
                slot: row.slot,
            })
            .collect(),
    })
}

/// Height the bar surface grows to while the status panel is open: the
/// strip plus the card, both from the CURRENT page size — so a panel
/// switch or a new row re-measures through the same call (the popout
/// size lesson: the box follows the content).
pub fn status_panel_surface_height(bar_height: u32, model: &BarModel, kind: StatusPanelKind) -> u32 {
    let content = status_panel_content(model, kind);
    let page_h = content
        .as_ref()
        .map(|content| crate::render::popout::page_size(content).1)
        .unwrap_or(0.0);
    bar_height + PANEL_SECTION_GAP as u32 + (page_h + 2.0 * POPUP_MARGIN) as u32
}

/// Draws the card and composites the popout page onto it (the page is
/// painted on its own scratch first — `paint_popout` paints at the
/// page's origin — then lands on the bar canvas at the page origin).
#[allow(clippy::too_many_arguments)]
fn draw_status_panel(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    _model: &BarModel,
    content: &crate::render::popout::Content,
    panel: &StatusPanelLayout,
    config: &BarConfig,
    s: f32,
) {
    let theme = &config.theme;
    let (rx, ry, rw, rh) = panel.rect;
    draw_pill(pixmap, rx * s, ry * s, rw * s, rh * s, rgba(theme.bg), rgba(theme.hover), POPUP_RADIUS * s);
    let page = tiny_skia::Pixmap::new(
        (panel.page_size.0 * s).ceil() as u32,
        (panel.page_size.1 * s).ceil() as u32,
    );
    let Some(mut page) = page else { return };
    crate::render::popout::paint_popout(&mut page, engine, content, config, s);
    pixmap.draw_pixmap(
        (panel.page_origin.0 * s).round() as i32,
        (panel.page_origin.1 * s).round() as i32,
        page.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

/// F10: the shared audio panel — header, volume slider (output), mute
/// rows and the transient write-failure line. Drawn exactly like the
/// notification center: pill background, accent title, switch rows.
fn draw_audio_panel(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    model: &BarModel,
    panel: &AudioPanelModel,
    layout: &AudioPanelLayout,
    theme: &Theme,
    s: f32,
) {
    let spec = TextSpec::from_theme(theme);
    let (rx, ry, rw, rh) = layout.rect;
    draw_pill(pixmap, rx * s, ry * s, rw * s, rh * s, rgba(theme.bg), rgba(theme.hover), POPUP_RADIUS * s);

    engine.draw_text(
        pixmap,
        "Audio",
        layout.title.0 * s,
        (layout.title.1 + (CENTER_HEADER_H - spec.line_height) / 2.0) * s,
        spec,
        s,
        rgba(theme.accent),
    );

    // Volume row: only a truthful value draws fill, handle and
    // percentage — an unavailable output shows a bare dimmed groove (S2:
    // disabled, never a retry; never an invented state). `value` is
    // `Some` only when the output is available, so the drawn control is
    // always live here; the drag override wins until it commits.
    let (_, value) = slider_display(
        model.audio.output.available,
        model.audio.output.volume,
        panel.slider_drag,
    );
    let (gx, gy, gw, gh) = layout.groove;
    fill_rounded(pixmap, gx * s, gy * s, gw * s, gh * s, 2.0 * s, rgba(theme.hover));
    if let Some(v) = value {
        let frac = v.clamp(0.0, 1.0) as f32;
        if frac > 0.0 {
            fill_rounded(pixmap, gx * s, gy * s, gw * frac * s, gh * s, 2.0 * s, rgba(theme.accent));
        }
        fill_circle(
            pixmap,
            (gx + gw * frac) * s,
            (gy + gh / 2.0) * s,
            AUDIO_SLIDER_HANDLE_R * s,
            rgba(theme.fg),
        );
        let pct = format!("{:.0}%", v * 100.0);
        engine.draw_text(
            pixmap,
            &pct,
            layout.pct.0 * s,
            (layout.pct.1 + (AUDIO_STATUS_H - spec.line_height) / 2.0) * s,
            spec,
            s,
            rgba(theme.fg),
        );
    }

    // Mute rows: label + switch; rows without a trustworthy state draw
    // the dimmed neutral switch (no claim) and, when the state is merely
    // stale, the qualifier word that says so.
    let output_row = mute_row_display(
        model.audio.output.available,
        model.audio.output.muted,
        false,
    );
    draw_mute_row(
        pixmap,
        engine,
        "Silenciar salida",
        None,
        layout.mute_output,
        layout.mute_output_switch,
        output_row,
        theme,
        spec,
        s,
    );
    let mic_row = mute_row_display(
        model.audio.mic.available,
        model.audio.mic.muted,
        model.audio_mic_stale,
    );
    let mic_qualifier = (mic_row.muted.is_none() && model.audio_mic_stale)
        .then_some("desconocido");
    draw_mute_row(
        pixmap,
        engine,
        "Silenciar micrófono",
        mic_qualifier,
        layout.mute_mic,
        layout.mute_mic_switch,
        mic_row,
        theme,
        spec,
        s,
    );

    // Transient failure line: the MEDIA transport line takes the row
    // when present (the newest outcome wins — verification), otherwise
    // the F10 audio write-failure line (cleared by the forced resync
    // snapshot the backend emits after the failure).
    let status_line = panel.media_status.as_ref().or(panel.status.as_ref());
    if let Some(status) = status_line {
        engine.draw_text(
            pixmap,
            status,
            layout.status.0 * s,
            (layout.status.1 + (AUDIO_STATUS_H - spec.line_height) / 2.0) * s,
            spec,
            s,
            rgba(theme.urgent),
        );
    }

    // F11 T4: the media card. The geometry is reserved unconditionally
    // (the F10 fixed-surface convention); live content draws only while
    // a player is displayed — an idle card says so in one dimmed line and
    // dimmed buttons (no claim, never an invented state).
    match &panel.media {
        Some(card) => {
            // Artwork: the decoded image scaled into the square (a
            // shared Arc — the pixels are never copied per frame), or a
            // dimmed note while nothing has loaded (fallback, S3).
            let (ax, ay, aw, ah) = layout.artwork;
            match &card.art {
                Some(art) => draw_icon(pixmap, art, layout::Rect::new(ax, ay, aw, ah), s),
                None => draw_note_placeholder(pixmap, ax, ay, aw, ah, dimmed(theme.fg), s),
            }
            // Title + artists, fitted to the MEASURED text column (the
            // verification round: the 40-char bound bounds the STRING,
            // not the DRAWN width — same class as the L9 island finding).
            // The fit runs against the same engine the line draws with,
            // so the drawn width cannot exceed the column for ANY font.
            // An empty artists line draws nothing, and a line too narrow
            // for even the ellipsis draws nothing (no overflow, no
            // invented text).
            let mut measure = RenderMeasure { engine: &mut *engine, spec, scale: 1.0 };
            let title = crate::media_ui::fit_to_width(
                &card.title,
                layout.media_title.2,
                theme.text.size,
                &mut measure,
            );
            let artists = crate::media_ui::fit_to_width(
                &card.artists,
                layout.media_artists.2,
                theme.text.size,
                &mut measure,
            );
            drop(measure);
            let title_color = rgba(theme.fg);
            if let Some(title) = title {
                engine.draw_text(
                    pixmap,
                    &title,
                    layout.media_title.0 * s,
                    (layout.media_title.1 + (layout.media_title.3 - spec.line_height) / 2.0) * s,
                    spec,
                    s,
                    title_color,
                );
            }
            if let Some(artists) = artists.filter(|line| !line.is_empty()) {
                engine.draw_text(
                    pixmap,
                    &artists,
                    layout.media_artists.0 * s,
                    (layout.media_artists.1
                        + (layout.media_artists.3 - spec.line_height) / 2.0)
                        * s,
                    spec,
                    s,
                    dimmed(theme.fg),
                );
            }
            // Transport: previous · play/pause · next. A capability the
            // player does not advertise draws dimmed; the press is inert
            // on the Shell side. Playing pauses (pause glyph), paused
            // plays (play glyph).
            draw_media_button(
                pixmap,
                layout.btn_previous,
                card.can_go_previous,
                MediaGlyph::Previous,
                theme,
                s,
            );
            let glyph = if card.status == crate::media::PlaybackStatus::Playing {
                MediaGlyph::Pause
            } else {
                MediaGlyph::Play
            };
            let enabled = match glyph {
                MediaGlyph::Pause => card.can_pause,
                _ => card.can_play,
            };
            draw_media_button(pixmap, layout.btn_play, enabled, glyph, theme, s);
            draw_media_button(
                pixmap,
                layout.btn_next,
                card.can_go_next,
                MediaGlyph::Next,
                theme,
                s,
            );
        }
        None => {
            let (ax, ay, _, ah) = layout.artwork;
            engine.draw_text(
                pixmap,
                "Sin reproducción activa",
                ax * s,
                (ay + (ah - spec.line_height) / 2.0) * s,
                spec,
                s,
                dimmed(theme.fg),
            );
            for rect in [layout.btn_previous, layout.btn_play, layout.btn_next] {
                draw_media_button(pixmap, rect, false, MediaGlyph::Play, theme, s);
            }
        }
    }
}

/// One transport glyph of the media card.
#[derive(Clone, Copy)]
enum MediaGlyph {
    Play,
    Pause,
    Previous,
    Next,
}

/// One media button: a rounded chip with the glyph centered. Disabled
/// buttons draw dimmed (the same no-claim convention as the mute rows).
/// The chip is the theme's raised card surface (F14), not the hover fill.
fn draw_media_button(
    pixmap: &mut Pixmap,
    rect: Rect,
    enabled: bool,
    glyph: MediaGlyph,
    theme: &Theme,
    s: f32,
) {
    let (x, y, w, h) = rect;
    let bg = if enabled { rgba(theme.card) } else { dimmed(theme.card) };
    fill_rounded(pixmap, x * s, y * s, w * s, h * s, (h / 2.0) * s, bg);
    let color = if enabled { rgba(theme.fg) } else { dimmed(theme.fg) };
    let cx = (x + w / 2.0) * s;
    let cy = (y + h / 2.0) * s;
    match glyph {
        MediaGlyph::Play => draw_play_glyph(pixmap, cx, cy, s, color),
        MediaGlyph::Pause => draw_pause_glyph(pixmap, cx, cy, s, color),
        MediaGlyph::Previous => draw_previous_glyph(pixmap, cx, cy, s, color),
        MediaGlyph::Next => draw_next_glyph(pixmap, cx, cy, s, color),
    }
}

fn draw_play_glyph(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    let r = 8.0 * s;
    fill_triangle(pixmap, [(cx - r * 0.6, cy - r), (cx - r * 0.6, cy + r), (cx + r, cy)], color);
}

fn draw_pause_glyph(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    let r = 7.0 * s;
    let w = 4.0 * s;
    fill_rounded(pixmap, cx - r, cy - r, w, 2.0 * r, 1.5 * s, color);
    fill_rounded(pixmap, cx + r - w, cy - r, w, 2.0 * r, 1.5 * s, color);
}

fn draw_previous_glyph(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    let r = 8.0 * s;
    let bar_w = 3.0 * s;
    fill_rounded(pixmap, cx - r, cy - r, bar_w, 2.0 * r, 1.5 * s, color);
    fill_triangle(
        pixmap,
        [
            (cx - r + bar_w + 1.0 * s, cy),
            (cx + r, cy - r),
            (cx + r, cy + r),
        ],
        color,
    );
}

fn draw_next_glyph(pixmap: &mut Pixmap, cx: f32, cy: f32, s: f32, color: [u8; 4]) {
    let r = 8.0 * s;
    let bar_w = 3.0 * s;
    fill_rounded(pixmap, cx + r - bar_w, cy - r, bar_w, 2.0 * r, 1.5 * s, color);
    fill_triangle(
        pixmap,
        [
            (cx + r - bar_w - 1.0 * s, cy),
            (cx - r, cy - r),
            (cx - r, cy + r),
        ],
        color,
    );
}

/// Dimmed note placeholder in the artwork square while nothing has
/// loaded for the displayed source (the S3 fallback — the card never
/// shows a stale or invented image).
fn draw_note_placeholder(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: [u8; 4],
    s: f32,
) {
    let head_r = 6.0 * s;
    let cx = x + w / 2.0 - 4.0 * s;
    let cy = y + h / 2.0 + 5.0 * s;
    fill_circle(pixmap, cx, cy, head_r, color);
    let stem_x = cx + head_r - 1.5 * s;
    let stem_y = y + h / 2.0 - 14.0 * s;
    fill_rounded(pixmap, stem_x, stem_y, 3.0 * s, (cy - stem_y) + head_r, 1.5 * s, color);
    fill_rounded(pixmap, stem_x, stem_y, 12.0 * s, 3.0 * s, 1.5 * s, color);
}

/// One mute row: label + switch. `muted: None` (unknown) draws the
/// dimmed track with the knob parked centered — a position claiming
/// neither on nor off — and an optional dimmed qualifier word.
fn draw_mute_row(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    label: &str,
    qualifier: Option<&str>,
    row: Rect,
    switch: Rect,
    display: MuteRowDisplay,
    theme: &Theme,
    spec: TextSpec<'_>,
    s: f32,
) {
    let color = if display.enabled { rgba(theme.fg) } else { dimmed(theme.fg) };
    engine.draw_text(
        pixmap,
        label,
        row.0 * s,
        (row.1 + (row.3 - spec.line_height) / 2.0) * s,
        spec,
        s,
        color,
    );
    if let Some(word) = qualifier {
        let ww = engine.measure(word, spec, 1.0);
        engine.draw_text(
            pixmap,
            word,
            (switch.0 - 8.0 - ww) * s,
            (switch.1 + (PANEL_SWITCH_H - spec.line_height) / 2.0) * s,
            spec,
            s,
            dimmed(theme.fg),
        );
    }
    // Switch: on = muted (accent track, on_accent knob), off = live (knob
    // left, fg knob), unknown = dimmed neutral. On means silencing active —
    // the same convention as the center's "No molestar" switch. The on
    // knob rides the accent fill, so it draws in on_accent (F14).
    let (sx, sy, sw, sh) = switch;
    let track = match display.muted {
        Some(true) => rgba(theme.accent),
        Some(false) => rgba(theme.hover),
        None => dimmed(theme.hover),
    };
    fill_rounded(pixmap, sx * s, sy * s, sw * s, sh * s, sh * s / 2.0, track);
    let knob_x = match display.muted {
        Some(true) => sx + sw - sh / 2.0,
        Some(false) => sx + sh / 2.0,
        None => sx + sw / 2.0,
    };
    let knob = match display.muted {
        Some(true) => rgba(theme.on_accent),
        Some(false) => rgba(theme.fg),
        None => dimmed(theme.fg),
    };
    fill_circle(pixmap, knob_x * s, (sy + sh / 2.0) * s, (sh / 2.0 - 2.0) * s, knob);
}

/// What one mute row displays. Rows whose state cannot be trusted render
/// disabled with no switch position at all: an unavailable device (S2:
/// disabled controls, never a retry) and a mic whose event stream was
/// lost (R1-1: a stale "muted" would be a false privacy assurance) both
/// carry `muted: None` — the switch draws a neutral, state-less knob and
/// presses are inert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MuteRowDisplay {
    /// Whether pressing the row may send a command.
    pub enabled: bool,
    /// `Some(true)` = muted (knob right, accent), `Some(false)` = live
    /// (knob left), `None` = unknown (dimmed, centered knob).
    pub muted: Option<bool>,
}

pub fn mute_row_display(available: bool, muted: bool, stale: bool) -> MuteRowDisplay {
    if !available || stale {
        MuteRowDisplay { enabled: false, muted: None }
    } else {
        MuteRowDisplay { enabled: true, muted: Some(muted) }
    }
}

/// What the volume slider displays: `(enabled, value)`. An unavailable
/// output disables the slider (S2: disabled, never a retry); while a
/// drag is live its UI-local value wins over the snapshot — the snapshot
/// only catches up when the drag commits its single command.
pub fn slider_display(
    available: bool,
    volume: Option<f64>,
    drag: Option<f64>,
) -> (bool, Option<f64>) {
    if !available {
        return (false, None);
    }
    (true, drag.or(volume))
}

/// Slider fraction (0.0..=1.0) for a pointer x over the groove.
pub fn audio_slider_fraction(x: f32, groove: Rect) -> f64 {
    (((x - groove.0) / groove.2).clamp(0.0, 1.0)) as f64
}

/// One theme swatch chip of the grid.
#[derive(Clone, Debug, PartialEq)]
pub struct SwatchChip {
    pub rect: Rect,
    /// Index into [`crate::themes::PRESETS`].
    pub preset: usize,
}

/// One slider row: the full row, its drag region and the groove.
#[derive(Clone, Debug, PartialEq)]
pub struct SliderRow {
    pub rect: Rect,
    /// Band around the groove that starts a drag (the thumb is easier to grab
    /// than the 4px track).
    pub hit: Rect,
    pub track: Rect,
    pub control: SliderControl,
}

/// One toggle row: the clickable row and the switch drawn at its right.
#[derive(Clone, Debug, PartialEq)]
pub struct ToggleRow {
    pub rect: Rect,
    pub switch: Rect,
    pub control: ToggleControl,
}

/// One per-output bar toggle row: "Barra en <output>" (F6).
#[derive(Clone, Debug, PartialEq)]
pub struct OutputToggleRow {
    pub rect: Rect,
    pub switch: Rect,
    pub name: String,
}

/// Geometry of the settings panel in BAR-CANVAS coordinates.
///
/// The panel renders inside the bar surface (the same mechanism as the popout),
/// so every rect here is already offset by the panel origin: `origin.1` is the
/// strip height and controls can be hit-tested with raw pointer coordinates
/// from the bar surface, with no per-surface translation.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsLayout {
    /// Panel position in bar-canvas coordinates (x clamped to the output).
    pub origin: (f32, f32),
    /// Panel size in logical pixels.
    pub size: (f32, f32),
    /// Close affordance in the top-right corner.
    pub close: Rect,
    /// Section headers with their top-left origin.
    pub headers: Vec<((f32, f32), &'static str)>,
    pub swatches: Vec<SwatchChip>,
    pub sliders: Vec<SliderRow>,
    pub toggles: Vec<ToggleRow>,
    /// Per-output bar toggles ("Monitores" section), one per connected
    /// output.
    pub output_rows: Vec<OutputToggleRow>,
}

impl SettingsLayout {
    /// The panel rect in bar-canvas coordinates.
    pub fn rect(&self) -> Rect {
        (self.origin.0, self.origin.1, self.size.0, self.size.1)
    }

    /// Whether the close affordance was clicked.
    pub fn close_at(&self, px: f32, py: f32) -> bool {
        rect_contains(self.close, px, py)
    }

    /// Index of the theme swatch under a bar-canvas pointer position.
    pub fn swatch_at(&self, px: f32, py: f32) -> Option<usize> {
        self.swatches
            .iter()
            .find(|chip| rect_contains(chip.rect, px, py))
            .map(|chip| chip.preset)
    }

    /// Index of the slider whose drag band contains the pointer.
    pub fn slider_at(&self, px: f32, py: f32) -> Option<usize> {
        self.sliders.iter().position(|row| rect_contains(row.hit, px, py))
    }

    /// Slider value for a pointer x, clamped to the control's range and
    /// snapped to whole units.
    pub fn slider_value_at(&self, index: usize, px: f32) -> Option<f32> {
        let row = self.sliders.get(index)?;
        let (min, max) = row.control.range();
        let frac = ((px - row.track.0) / row.track.2.max(1.0)).clamp(0.0, 1.0);
        Some((min + frac * (max - min)).round().clamp(min, max))
    }

    /// Index of the toggle row (its whole row is the flip region).
    pub fn toggle_at(&self, px: f32, py: f32) -> Option<usize> {
        self.toggles.iter().position(|row| rect_contains(row.rect, px, py))
    }

    /// Name of the per-output bar toggle under a pointer position (F6).
    pub fn output_toggle_at(&self, px: f32, py: f32) -> Option<String> {
        self.output_rows
            .iter()
            .find(|row| rect_contains(row.rect, px, py))
            .map(|row| row.name.clone())
    }
}

/// Lays the panel out centered horizontally in `bounds` (the output size in
/// logical pixels), directly below the bar strip, and clamps its 360px width
/// to the output. Vertical placement is always `BAR_HEIGHT`: the panel rides
/// inside the bar surface, whose height grows to [`BAR_HEIGHT_SETTINGS`].
pub fn layout_settings_panel(bounds: (f32, f32), output_bars: &[(String, bool)]) -> SettingsLayout {
    let max_w = (bounds.0 - PANEL_MARGIN * 2.0).max(1.0);
    let width = SETTINGS_PANEL_WIDTH.min(max_w);
    let height = settings_panel_height(output_bars.len());
    let x = ((bounds.0 - width) / 2.0).clamp(0.0, (bounds.0 - width).max(0.0));

    let left = PANEL_PADDING;
    let content_w = (width - PANEL_PADDING * 2.0).max(1.0);
    let mut y = PANEL_PADDING;
    let mut headers = Vec::new();
    let mut swatches = Vec::new();
    let mut sliders = Vec::new();
    let mut toggles = Vec::new();
    let mut output_rows = Vec::new();

    // "Tema": a two-column grid, one swatch per preset.
    headers.push(((left, y), "Tema"));
    y += PANEL_HEADER_HEIGHT + PANEL_HEADER_GAP;
    let chip_w = (content_w - PANEL_SWATCH_GAP * (PANEL_SWATCH_COLUMNS as f32 - 1.0))
        / PANEL_SWATCH_COLUMNS as f32;
    for index in 0..themes::PRESETS.len() {
        let column = index % PANEL_SWATCH_COLUMNS;
        let row = index / PANEL_SWATCH_COLUMNS;
        swatches.push(SwatchChip {
            rect: (
                left + column as f32 * (chip_w + PANEL_SWATCH_GAP),
                y + row as f32 * (PANEL_SWATCH_HEIGHT + PANEL_SWATCH_GAP),
                chip_w,
                PANEL_SWATCH_HEIGHT,
            ),
            preset: index,
        });
    }
    let swatch_rows = themes::PRESETS.len().div_ceil(PANEL_SWATCH_COLUMNS);
    y += swatch_rows as f32 * PANEL_SWATCH_HEIGHT
        + swatch_rows.saturating_sub(1) as f32 * PANEL_SWATCH_GAP
        + PANEL_SECTION_GAP;

    // "Apariencia": labeled sliders (bar/tray geometry, typography and
    // the F14 T2 shape/spacing controls).
    headers.push(((left, y), "Apariencia"));
    y += PANEL_HEADER_HEIGHT + PANEL_HEADER_GAP;
    for (index, control) in SliderControl::ALL.into_iter().enumerate() {
        let track = (
            left,
            y + PANEL_SLIDER_TRACK_Y,
            content_w,
            PANEL_SLIDER_TRACK_H,
        );
        sliders.push(SliderRow {
            rect: (left, y, content_w, PANEL_SLIDER_HEIGHT),
            // Row-bound grab: the band is exactly the row, so a click in
            // any row (label included) starts only THAT row's slider —
            // never the preceding row's.
            hit: (left, y, content_w, PANEL_SLIDER_HEIGHT),
            track,
            control,
        });
        y += PANEL_SLIDER_HEIGHT;
        if index + 1 < SliderControl::ALL.len() {
            y += PANEL_SLIDER_GAP;
        }
    }
    y += PANEL_SECTION_GAP;

    // "Comportamiento": toggles (v1 bool controls). The F17 "Estilo"
    // selector LEADS the section: it is the shell's headline switch, and
    // one row is all the 720px budget can spare for it.
    headers.push(((left, y), "Comportamiento"));
    y += PANEL_HEADER_HEIGHT + PANEL_HEADER_GAP;
    let behavior: Vec<ToggleControl> = std::iter::once(ToggleControl::DesktopStyle)
        .chain(
            ToggleControl::ALL
                .into_iter()
                .filter(|control| *control != ToggleControl::DesktopStyle),
        )
        .collect();
    let behavior_count = behavior.len();
    for (index, control) in behavior.into_iter().enumerate() {
        toggles.push(ToggleRow {
            rect: (left, y, content_w, PANEL_TOGGLE_HEIGHT),
            switch: (
                left + content_w - PANEL_SWITCH_W,
                y + (PANEL_TOGGLE_HEIGHT - PANEL_SWITCH_H) / 2.0,
                PANEL_SWITCH_W,
                PANEL_SWITCH_H,
            ),
            control,
        });
        y += PANEL_TOGGLE_HEIGHT;
        if index + 1 < behavior_count {
            y += PANEL_TOGGLE_GAP;
        }
    }

    // "Monitores": one bar toggle per connected output (F6). Absent
    // section when there is nothing connected (never the daily case).
    if !output_bars.is_empty() {
        headers.push(((left, y), "Monitores"));
        y += PANEL_HEADER_HEIGHT + PANEL_HEADER_GAP;
        for (index, (name, _enabled)) in output_bars.iter().enumerate() {
            output_rows.push(OutputToggleRow {
                rect: (left, y, content_w, PANEL_TOGGLE_HEIGHT),
                switch: (
                    left + content_w - PANEL_SWITCH_W,
                    y + (PANEL_TOGGLE_HEIGHT - PANEL_SWITCH_H) / 2.0,
                    PANEL_SWITCH_W,
                    PANEL_SWITCH_H,
                ),
                name: name.clone(),
            });
            y += PANEL_TOGGLE_HEIGHT;
            if index + 1 < output_bars.len() {
                y += PANEL_TOGGLE_GAP;
            }
        }
    }

    // Re-home the panel-local geometry into the bar canvas: the panel starts
    // just below the strip. Everything main hit-tests is already absolute.
    let ox = x;
    let oy = BAR_HEIGHT as f32;
    let shift = |r: Rect| (r.0 + ox, r.1 + oy, r.2, r.3);
    SettingsLayout {
        origin: (ox, oy),
        size: (width, height),
        close: shift((width - PANEL_PADDING - 18.0, PANEL_PADDING, 18.0, 18.0)),
        headers: headers
            .into_iter()
            .map(|((hx, hy), title)| ((hx + ox, hy + oy), title))
            .collect(),
        swatches: swatches
            .into_iter()
            .map(|chip| SwatchChip { rect: shift(chip.rect), preset: chip.preset })
            .collect(),
        sliders: sliders
            .into_iter()
            .map(|row| SliderRow {
                rect: shift(row.rect),
                hit: shift(row.hit),
                track: shift(row.track),
                control: row.control,
            })
            .collect(),
        toggles: toggles
            .into_iter()
            .map(|row| ToggleRow {
                rect: shift(row.rect),
                switch: shift(row.switch),
                control: row.control,
            })
            .collect(),
        output_rows: output_rows
            .into_iter()
            .map(|row| OutputToggleRow {
                rect: shift(row.rect),
                switch: shift(row.switch),
                name: row.name,
            })
            .collect(),
    }
}

/// The settings panel laid out for its OWN layer surface (F17 T2): the
/// framed desktop hosts the panel on a dedicated top-layer sheet — there
/// is no bar canvas to grow — so the same panel geometry is re-homed to
/// (0, 0) surface-local coordinates.
pub struct StandaloneSettings {
    /// The panel, surface-local (origin at (0, 0)).
    pub layout: SettingsLayout,
    /// The centered x within the output: the caller's layer-surface left
    /// margin.
    pub x: f32,
    /// The panel's logical size (the requested surface size).
    pub size: (f32, f32),
}

/// Lays the panel out for its own surface over an output of `bounds`.
/// Identical content and size to [`layout_settings_panel`], shifted by
/// minus the bar-canvas origin.
pub fn layout_standalone_settings_panel(
    bounds: (f32, f32),
    output_bars: &[(String, bool)],
) -> StandaloneSettings {
    let bar = layout_settings_panel(bounds, output_bars);
    let (ox, oy) = bar.origin;
    let unshift = |r: Rect| (r.0 - ox, r.1 - oy, r.2, r.3);
    let shift_row = |row: &ToggleRow| ToggleRow {
        rect: unshift(row.rect),
        switch: unshift(row.switch),
        control: row.control,
    };
    StandaloneSettings {
        x: ox,
        size: bar.size,
        layout: SettingsLayout {
            origin: (0.0, 0.0),
            size: bar.size,
            close: unshift(bar.close),
            headers: bar
                .headers
                .iter()
                .map(|((hx, hy), title)| ((hx - ox, hy - oy), *title))
                .collect(),
            swatches: bar
                .swatches
                .iter()
                .map(|chip| SwatchChip { rect: unshift(chip.rect), preset: chip.preset })
                .collect(),
            sliders: bar
                .sliders
                .iter()
                .map(|row| SliderRow {
                    rect: unshift(row.rect),
                    hit: unshift(row.hit),
                    track: unshift(row.track),
                    control: row.control,
                })
                .collect(),
            toggles: bar.toggles.iter().map(shift_row).collect(),
            output_rows: bar
                .output_rows
                .iter()
                .map(|row| OutputToggleRow {
                    rect: unshift(row.rect),
                    switch: unshift(row.switch),
                    name: row.name.clone(),
                })
                .collect(),
        },
    }
}

/// Hex preset color to bytes, falling back to black on bad data (the presets
/// are unit-tested, so this never happens in practice).
fn preset_color(hex: &str) -> [u8; 4] {
    match Rgba::parse_hex(hex) {
        Ok(color) => rgba(color),
        Err(_) => [0, 0, 0, 255],
    }
}

/// Draws the panel into the bar canvas at `layout.origin`.
pub fn draw_settings_panel(
    pixmap: &mut Pixmap,
    engine: &mut TextEngine,
    layout: &SettingsLayout,
    model: &SettingsModel,
    theme: &Theme,
    scale: f32,
) {
    let s = scale;
    let (ox, oy) = (layout.origin.0 * s, layout.origin.1 * s);
    let (w, h) = (layout.size.0 * s, layout.size.1 * s);
    fill_rounded(pixmap, ox, oy, w, h, PANEL_RADIUS * s, rgba(theme.hover));
    fill_rounded(
        pixmap,
        ox + s,
        oy + s,
        w - 2.0 * s,
        h - 2.0 * s,
        (PANEL_RADIUS - 1.0) * s,
        rgba(theme.bg),
    );

    // Dedicated compact metrics (see SETTINGS_TEXT_LINE): panel label
    // and value ink stays clear of the slider tracks at any theme
    // line_height.
    let spec = TextSpec { line_height: SETTINGS_TEXT_LINE, ..TextSpec::from_theme(theme) };
    // Close affordance: a hover circle with an X.
    let (close_x, close_y, close_w, close_h) = layout.close;
    fill_circle(
        pixmap,
        (close_x + close_w / 2.0) * s,
        (close_y + close_h / 2.0) * s,
        (close_w / 2.0) * s,
        rgba(theme.hover),
    );
    let inset = 5.0;
    for (from, to) in [
        ((close_x + inset, close_y + inset), (close_x + close_w - inset, close_y + close_h - inset)),
        ((close_x + close_w - inset, close_y + inset), (close_x + inset, close_y + close_h - inset)),
    ] {
        stroke_polyline(
            pixmap,
            &[(from.0 * s, from.1 * s), (to.0 * s, to.1 * s)],
            1.6 * s,
            rgba(theme.fg),
        );
    }
    for ((x, y), title) in &layout.headers {
        engine.draw_text(pixmap, title, x * s, y * s, spec, s, rgba(theme.accent));
    }

    // Theme swatches: preset bg, accent + hover dots, name in the preset
    // fg. The SELECTED preset gets the accent ring; the HOVERED one a 1px
    // fg ring (F14): real pointer feedback, never confounded with the
    // pending selection.
    for chip in &layout.swatches {
        let Some(preset) = themes::PRESETS.get(chip.preset) else {
            continue;
        };
        let (x, y, cw, ch) = chip.rect;
        let bg = preset_color(preset.bg);
        let selected = model.selected_theme == Some(chip.preset);
        let hovered = !selected && model.hover_swatch == Some(chip.preset);
        if selected {
            fill_rounded(pixmap, x * s, y * s, cw * s, ch * s, PANEL_SWATCH_RADIUS * s, rgba(theme.accent));
            fill_rounded(
                pixmap,
                (x + 2.0) * s,
                (y + 2.0) * s,
                (cw - 4.0) * s,
                (ch - 4.0) * s,
                (PANEL_SWATCH_RADIUS - 2.0) * s,
                bg,
            );
        } else if hovered {
            fill_rounded(pixmap, x * s, y * s, cw * s, ch * s, PANEL_SWATCH_RADIUS * s, rgba(theme.fg));
            fill_rounded(
                pixmap,
                (x + 1.0) * s,
                (y + 1.0) * s,
                (cw - 2.0) * s,
                (ch - 2.0) * s,
                (PANEL_SWATCH_RADIUS - 1.0) * s,
                bg,
            );
        } else {
            fill_rounded(pixmap, x * s, y * s, cw * s, ch * s, PANEL_SWATCH_RADIUS * s, bg);
        }
        let cy = y + ch / 2.0;
        fill_circle(pixmap, (x + 12.0) * s, cy * s, 4.0 * s, preset_color(preset.accent));
        fill_circle(pixmap, (x + 24.0) * s, cy * s, 4.0 * s, preset_color(preset.hover));
        let ty = y + (ch - spec.line_height) / 2.0;
        engine.draw_text(
            pixmap,
            preset.name,
            (x + 34.0) * s,
            ty * s,
            spec,
            s,
            preset_color(preset.fg),
        );
    }

    // Sliders: label + live value, accent fill up to the thumb.
    for row in &layout.sliders {
        let value = row.control.value(&model.state);
        let (min, max) = row.control.range();
        engine.draw_text(
            pixmap,
            row.control.label(),
            row.rect.0 * s,
            row.rect.1 * s,
            spec,
            s,
            rgba(theme.fg),
        );
        let value_text = format!("{value:.0}");
        let value_w = engine.measure(&value_text, spec, s);
        engine.draw_text(
            pixmap,
            &value_text,
            (row.rect.0 + row.rect.2) * s - value_w,
            row.rect.1 * s,
            spec,
            s,
            rgba(theme.accent),
        );
        let (tx, ty, tw, th) = row.track;
        fill_rounded(pixmap, tx * s, ty * s, tw * s, th * s, th / 2.0 * s, rgba(theme.hover));
        let frac = ((value - min) / (max - min)).clamp(0.0, 1.0);
        if frac > 0.0 {
            fill_rounded(
                pixmap,
                tx * s,
                ty * s,
                tw * frac * s,
                th * s,
                th / 2.0 * s,
                rgba(theme.accent),
            );
        }
        fill_circle(
            pixmap,
            (tx + tw * frac) * s,
            (ty + th / 2.0) * s,
            PANEL_SLIDER_THUMB_R * s,
            rgba(theme.fg),
        );
    }

    // Toggles: label + a switch with a sliding knob.
    for row in &layout.toggles {
        let on = row.control.value(&model.state);
        let label_y = row.rect.1 + (row.rect.3 - spec.line_height) / 2.0;
        engine.draw_text(
            pixmap,
            row.control.label(),
            row.rect.0 * s,
            label_y * s,
            spec,
            s,
            rgba(theme.fg),
        );
        let (x, y, sw, sh) = row.switch;
        let track = if on { rgba(theme.accent) } else { rgba(theme.hover) };
        fill_rounded(pixmap, x * s, y * s, sw * s, sh * s, sh / 2.0 * s, track);
        let knob_x = if on { x + sw - sh / 2.0 } else { x + sh / 2.0 };
        fill_circle(
            pixmap,
            knob_x * s,
            (y + sh / 2.0) * s,
            (sh / 2.0 - 2.0) * s,
            // On-accent knob (F14): the on knob rides the accent fill.
            if on { rgba(theme.on_accent) } else { rgba(theme.fg) },
        );
    }

    // Per-output bar toggles: "Barra en <output>" + the same switch (F6).
    for row in &layout.output_rows {
        let on = model
            .output_bars
            .iter()
            .find(|(name, _)| *name == row.name)
            .is_some_and(|(_, enabled)| *enabled);
        let label = format!("Barra en {}", row.name);
        let label_y = row.rect.1 + (row.rect.3 - spec.line_height) / 2.0;
        engine.draw_text(
            pixmap,
            &label,
            row.rect.0 * s,
            label_y * s,
            spec,
            s,
            rgba(theme.fg),
        );
        let (x, y, sw, sh) = row.switch;
        let track = if on { rgba(theme.accent) } else { rgba(theme.hover) };
        fill_rounded(pixmap, x * s, y * s, sw * s, sh * s, sh / 2.0 * s, track);
        let knob_x = if on { x + sw - sh / 2.0 } else { x + sh / 2.0 };
        fill_circle(
            pixmap,
            knob_x * s,
            (y + sh / 2.0) * s,
            (sh / 2.0 - 2.0) * s,
            // On-accent knob (F14), same as the main toggles.
            if on { rgba(theme.on_accent) } else { rgba(theme.fg) },
        );
    }
}

/// Linear blend of two colors; `t` 0 keeps `a`, 1 gives `b`.
fn mix(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    let channel = |x: u8, y: u8| (x as f32 * (1.0 - t) + y as f32 * t).round() as u8;
    [
        channel(a[0], b[0]),
        channel(a[1], b[1]),
        channel(a[2], b[2]),
        255,
    ]
}

/// Relative luminance (WCAG): sRGB channels linearized and weighted.
fn luminance(color: [u8; 4]) -> f32 {
    let channel = |value: u8| {
        let c = f32::from(value) / 255.0;
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color[0]) + 0.7152 * channel(color[1]) + 0.0722 * channel(color[2])
}

/// WCAG contrast ratio between two opaque colors (always >= 1.0).
fn contrast_ratio(a: [u8; 4], b: [u8; 4]) -> f32 {
    let (light, dark) = if luminance(a) >= luminance(b) { (a, b) } else { (b, a) };
    (luminance(light) + 0.05) / (luminance(dark) + 0.05)
}

/// A fixed Tokyo palette glyph color on the theme's card: raw when it
/// clears 3:1, else a VERIFIED ink-mix ladder (50% → 75% → full fg);
/// opaque black/white when even fg fails on its own surface.
fn glyph_color(fixed: [u8; 4], theme: &Theme) -> [u8; 4] {
    let card = rgba(theme.card);
    if contrast_ratio(fixed, card) >= 3.0 {
        return fixed;
    }
    let fg = rgba(theme.fg);
    for t in [0.5, 0.75] {
        let mixed = mix(fixed, fg, t);
        if contrast_ratio(mixed, card) >= 3.0 {
            return mixed;
        }
    }
    if contrast_ratio(fg, card) >= 3.0 {
        return fg;
    }
    // Even fg fails on its own card: opaque black/white, whichever reads
    // better — that choice is always >= ~4.6:1, so the floor still holds.
    let black = contrast_ratio([0, 0, 0, 255], card);
    let white = contrast_ratio([255, 255, 255, 255], card);
    if black >= white {
        [0, 0, 0, 255]
    } else {
        [255, 255, 255, 255]
    }
}

/// Converts a premultiplied RGBA8 tiny-skia canvas into little-endian
/// ARGB8888 byte order (B, G, R, A) for wl_shm buffers. Alpha is preserved.
/// `dst` may be longer than `src`: shm pool slots are alignment-padded, so
/// the buffer slice can exceed the canvas by up to the alignment slack;
/// those trailing bytes are left untouched.
pub fn rgba_to_bgra(src: &[u8], dst: &mut [u8]) {
    assert!(
        dst.len() >= src.len(),
        "destination buffer smaller than canvas"
    );
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokyo Night palette the bar styles with by default (RGBA, opaque):
    /// test probes for the pre-F14 pixel look, identical to
    /// `Theme::tokyo_night()`.
    const TOKYO_NIGHT: Colors = Colors {
        bg: [26, 27, 38, 255],        // #1a1b26
        fg: [192, 202, 245, 255],     // #c0caf5
        accent: [122, 162, 247, 255], // #7aa2f7
        hover: [47, 51, 77, 255],     // #2f334d
    };

    /// Pre-F14 probe shape kept so the pinned pixel tests stay readable.
    #[derive(Clone, Copy)]
    struct Colors {
        bg: [u8; 4],
        fg: [u8; 4],
        accent: [u8; 4],
        hover: [u8; 4],
    }

    pub(crate) fn test_model() -> BarModel {
        BarModel {
system: None,
            workspaces: vec![
                WsChip { label: "1".into(), focused: true, urgent: false },
                WsChip { label: "2".into(), focused: false, urgent: false },
            ],
            focused_app: String::new(),
            focused_app_title: String::new(),
            focused_app_icon: None,
            today: None,
            notif_unseen: 0,
            notif_center: None,
            toasts: Vec::new(),
            time_text: "10:30".into(),
            date_text: "lun 25 dic".into(),
            popup_open: false,
            brightness: 100.0,
            hover_hora: false,
            hover_button: None,
            tray: Vec::new(),
            audio: audio::AudioState::default(),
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

    fn config() -> BarConfig {
        BarConfig::default()
    }

    #[test]
    fn rgba_to_bgra_swaps_channels_and_keeps_alpha() {
        let src = [1, 2, 3, 4, 200, 100, 50, 255, 10, 20, 30, 128];
        let mut dst = [0u8; 12];
        rgba_to_bgra(&src, &mut dst);
        assert_eq!(dst, [3, 2, 1, 4, 50, 100, 200, 255, 30, 20, 10, 128]);
    }

    // --- F10 audio indicator glyphs ---

    /// Draws the default bar with the given audio snapshot at scale 1.
    fn draw_audio(model_audio: audio::AudioState) -> (Pixmap, BarLayout) {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let mut model = test_model();
        model.audio = model_audio;
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);
        (pixmap, layout)
    }

    /// Both devices available: speaker at 75%, mic at 60%, unmuted.
    fn live() -> audio::AudioState {
        audio::AudioState {
            output: audio::DeviceState {
                volume: Some(0.75),
                muted: false,
                available: true,
                ..Default::default()
            },
            mic: audio::DeviceState {
                volume: Some(0.6),
                muted: false,
                available: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// One logical point inside a 16px chip rect, rounded to a pixel.
    fn at(rect: Rect, dx: f32, dy: f32) -> (u32, u32) {
        ((rect.0 + dx) as u32, (rect.1 + dy) as u32)
    }

    #[test]
    fn audio_indicators_draw_two_distinct_live_glyphs() {
        let (pixmap, layout) = draw_audio(live());
        assert_eq!(layout.audio.len(), 2);
        assert_eq!(layout.audio[0].1, Device::Output);
        assert_eq!(layout.audio[1].1, Device::Mic);
        let fg = rgba(config().theme.fg);
        let is_fg = |x: u32, y: u32| {
            pixmap
                .pixel(x, y)
                .is_some_and(|p| [p.red(), p.green(), p.blue()] == [fg[0], fg[1], fg[2]])
        };
        // Solid glyph pixels: speaker driver box, mic capsule.
        let (sx, sy) = at(layout.audio[0].0, 3.0, 8.0);
        assert!(is_fg(sx, sy), "expected speaker glyph pixels");
        let (mx, my) = at(layout.audio[1].0, 8.0, 5.0);
        assert!(is_fg(mx, my), "expected mic glyph pixels");
        // Unmuted mic: the slash corner stays clean.
        let (nx, ny) = at(layout.audio[1].0, 3.0, 3.0);
        assert!(!is_fg(nx, ny), "unmuted mic must not draw a slash");

        // The two glyphs are distinct: their 16x16 chip windows differ.
        let stride = pixmap.width() as usize * 4;
        let data = pixmap.data();
        let window = |r: Rect| -> Vec<u8> {
            let x0 = r.0 as usize * 4;
            (r.1 as usize..r.1 as usize + 16)
                .flat_map(|y| &data[y * stride + x0..y * stride + x0 + 64])
                .copied()
                .collect()
        };
        assert_ne!(
            window(layout.audio[0].0),
            window(layout.audio[1].0),
            "speaker and mic glyphs must differ"
        );
    }

    #[test]
    fn speaker_glyph_waves_track_volume() {
        let fg = rgba(config().theme.fg);
        let fg = [fg[0], fg[1], fg[2]];
        let has_wave = |volume: f64, probe_dx: f32| {
            let mut s = live();
            s.output.volume = Some(volume);
            let (pixmap, layout) = draw_audio(s);
            let (x, y) = at(layout.audio[0].0, probe_dx, 8.0);
            pixmap
                .pixel(x, y)
                .is_some_and(|p| [p.red(), p.green(), p.blue()] == fg)
        };
        // Inner wave right of the cone mouth (stroke centerline), outer
        // wave further right.
        assert!(has_wave(0.75, 11.0), "inner wave above half volume");
        assert!(has_wave(0.75, 14.0), "outer wave above half volume");
        assert!(has_wave(0.2, 11.0), "inner wave at low volume");
        assert!(!has_wave(0.2, 14.0), "no outer wave at low volume");
        assert!(!has_wave(0.0, 11.0), "no waves at zero volume");
        assert!(!has_wave(0.0, 14.0), "no waves at zero volume");
    }

    #[test]
    fn muted_audio_glyphs_draw_a_slash() {
        let fg = rgba(config().theme.fg);
        let fg = [fg[0], fg[1], fg[2]];
        let pixel_is_fg = |p: &Pixmap, x: u32, y: u32| {
            p.pixel(x, y)
                .is_some_and(|px| [px.red(), px.green(), px.blue()] == fg)
        };

        // Muted mic: the slash crosses the chip's diagonal corner.
        let mut s = live();
        s.mic.muted = true;
        let (pixmap, layout) = draw_audio(s);
        let (x, y) = at(layout.audio[1].0, 3.0, 3.0);
        assert!(pixel_is_fg(&pixmap, x, y), "expected a slash on the muted mic");

        // Unmuted: the same corner stays clean.
        let (pixmap, layout) = draw_audio(live());
        let (x, y) = at(layout.audio[1].0, 3.0, 3.0);
        assert!(!pixel_is_fg(&pixmap, x, y), "unmuted mic must stay slash-free");

        // Muted speaker: waves are replaced by the slash.
        let mut s = live();
        s.output.muted = true;
        let (pixmap, layout) = draw_audio(s);
        let chip = layout.audio[0].0;
        let (x, y) = at(chip, 14.0, 8.0);
        assert!(!pixel_is_fg(&pixmap, x, y), "muted speaker draws no waves");
        let (x, y) = at(chip, 12.0, 12.0);
        assert!(pixel_is_fg(&pixmap, x, y), "expected a slash on the muted speaker");
    }

    #[test]
    fn unavailable_audio_glyphs_draw_dimmed() {
        // Default snapshot: both devices unavailable. The glyphs composite
        // over the opaque island pill, so "dimmed" is a blended color: it
        // must be neither the full-strength fg nor the bare background.
        let theme = config().theme;
        let fg = rgba(theme.fg);
        let bg = rgba(theme.bg);
        let rgb = |p: tiny_skia::PremultipliedColorU8| [p.red(), p.green(), p.blue()];
        let fg3 = [fg[0], fg[1], fg[2]];
        let bg3 = [bg[0], bg[1], bg[2]];
        let (pixmap, layout) = draw_audio(audio::AudioState::default());
        let (x, y) = at(layout.audio[0].0, 3.0, 8.0);
        let dim = pixmap.pixel(x, y).expect("pixel");
        assert_eq!(dim.alpha(), 255, "glyph composites over the opaque pill");
        assert_ne!(rgb(dim), fg3, "dimmed glyph is not the opaque fg");
        assert_ne!(rgb(dim), bg3, "unavailable glyph must still draw");
        let (x, y) = at(layout.audio[1].0, 8.0, 5.0);
        let dim = pixmap.pixel(x, y).expect("pixel");
        assert_ne!(rgb(dim), fg3, "dimmed mic is not the opaque fg");
        assert_ne!(rgb(dim), bg3, "unavailable mic must still draw");

        // Available: the same probes are the full-strength fg.
        let (pixmap, layout) = draw_audio(live());
        let (x, y) = at(layout.audio[0].0, 3.0, 8.0);
        let p = pixmap.pixel(x, y).expect("pixel");
        assert_eq!(rgb(p), fg3);
    }

    #[test]
    fn focused_app_icon_stays_off_the_audio_chips_in_shared_islands() {
        // [audio, focused_app] sharing an island with an icon-only app:
        // the icon centers in the app module's region, never over the
        // audio chips. Standalone islands keep the centered draw (tested
        // by draw_bar_draws_focused_app_icon_in_its_slot).
        let mut engine = TextEngine::new();
        let doc = Document::parse(
            "[module.snd]\ntype = \"audio\"\n[module.app]\ntype = \"focused_app\"\n\n\
             [[slot]]\nmodules = [\"snd\", \"app\"]\n",
        )
        .expect("document");
        let config = BarConfig::new(doc).expect("config");
        let mut model = test_model();
        model.focused_app = "Firefox".into();
        let mut icon = Pixmap::new(4, 4).expect("icon");
        icon.data_mut().fill(255);
        model.focused_app_icon = Some(icon);
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let (islands, hit) = layout_frame(400.0, &mut engine, &model, &config);
        draw_bar(&mut pixmap, &mut engine, &model, &config, 1.0);

        assert_eq!(islands.len(), 1);
        let (_, app_region) = islands[0]
            .module_rects
            .iter()
            .find(|(id, _)| {
                config
                    .document
                    .modules
                    .get(id)
                    .is_some_and(|decl| decl.kind == ModuleKind::FocusedApp)
            })
            .expect("app region");

        let white = |p: tiny_skia::PremultipliedColorU8| p.red() >= 250 && p.alpha() > 200;
        let white_in = |r: layout::Rect| -> u32 {
            let mut n = 0;
            for x in r.x as u32..(r.x + r.width) as u32 {
                for y in r.y as u32..(r.y + r.height) as u32 {
                    if pixmap.pixel(x, y).is_some_and(|p| white(p)) {
                        n += 1;
                    }
                }
            }
            n
        };
        // Icon pixels live inside the app region…
        assert!(white_in(*app_region) > 8, "expected the icon inside the app region");
        // …and never inside either audio chip.
        for (chip, _) in &hit.audio {
            let r = layout::Rect::new(chip.0, chip.1, chip.2, chip.3);
            assert_eq!(white_in(r), 0, "icon must not overlay an audio chip");
        }
    }

    // --- F10 slice B: the shared audio panel ---

    /// Draws the tall canvas (strip + panel) with the given audio state,
    /// panel bookkeeping and mic-stale mark; returns canvas + layout.
    fn draw_audio_panel_of(
        state: audio::AudioState,
        panel: AudioPanelModel,
        mic_stale: bool,
    ) -> (Pixmap, BarLayout) {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(1440, audio_panel_surface_height(40)).expect("pixmap");
        let mut model = test_model();
        model.audio = state;
        model.audio_panel = Some(panel);
        model.audio_mic_stale = mic_stale;
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);
        (pixmap, layout)
    }

    #[test]
    #[test]
    fn status_panel_layout_follows_its_content_and_translates_rows() {
        // F18 T5 (S6), the popout size lesson: the classic panel's box
        // is measured from the CURRENT page — the Wi-Fi password entry
        // page is a different box than the list, and the surface height
        // follows the same measure.
        let mut model = BarModel::default();
        model.wifi = Some(crate::wifi::WifiState { enabled: true, networks: Vec::new() });
        let list = layout_status_panel(1440.0, 40.0, &model, StatusPanelKind::Wifi)
            .expect("the list page lays out while the state exists");
        assert_eq!(list.kind, StatusPanelKind::Wifi);
        // Rows translate into bar-canvas coordinates (the press route
        // hits the published layout, never a re-measure).
        if let Some(row) = list.rows.first() {
            assert!(row.rect.1 >= list.rect.1, "rows sit inside the card");
            assert!(row.rect.0 >= list.rect.0 && row.rect.0 + row.rect.2 <= list.rect.0 + list.rect.2);
        } else {
            panic!("the Wi-Fi list page publishes its toggle row");
        }
        // The entry page replaces the list: a different page size, the
        // same call — this is the re-measure the wiring triggers.
        model.wifi_entry = Some(crate::render::popout::WifiEntryView {
            ssid: "casa".into(),
            mask: "****".into(),
        });
        let entry = layout_status_panel(1440.0, 40.0, &model, StatusPanelKind::Wifi)
            .expect("the entry page lays out while the state exists");
        assert_ne!(
            entry.page_size.1, list.page_size.1,
            "the entry page measures differently than the list"
        );
        // The surface height follows the page measure for either page.
        assert_eq!(
            status_panel_surface_height(40, &model, StatusPanelKind::Wifi) as f32,
            40.0 + entry.rect.3 + 12.0,
            "strip + gap + card, from the current page"
        );
        // A vanished state suppresses the page (never an empty box).
        model.wifi = None;
        model.wifi_entry = None;
        assert!(layout_status_panel(1440.0, 40.0, &model, StatusPanelKind::Wifi).is_none());
    }

    fn audio_panel_layout_hit_tests_and_surface_height() {
        // The panel starts at the strip's height and the surface covers
        // strip + panel — for ANY bar height, so a height-changing reload
        // re-syncs origin and surface together (verifier advisory).
        let layout = layout_audio_panel((1440.0, 40.0));
        assert_eq!(layout.rect.0, (1440.0 - AUDIO_PANEL_W) / 2.0);
        assert_eq!(layout.rect.1, 40.0);
        let tall = layout_audio_panel((1440.0, 48.0));
        assert_eq!(tall.rect.1, 48.0, "the panel origin tracks the strip height");
        assert_eq!(
            audio_panel_surface_height(48) as f32,
            48.0 + tall.rect.3,
            "a height-changing reload must re-sync the surface with the origin"
        );
        // Centered under the strip; on a narrow bar it clamps to it.
        let narrow = layout_audio_panel((280.0, 40.0));
        assert_eq!(narrow.rect.0, 0.0);
        assert_eq!(narrow.rect.2, 280.0);
        assert!(audio_panel_surface_height(40) as f32 >= 40.0 + layout.rect.3);

        // Pure hit test: the drag band, both mute rows, nothing else.
        let (gx, gy, gw, gh) = layout.groove;
        assert_eq!(
            audio_panel_hit(&layout, gx + gw * 0.5, gy + gh / 2.0),
            AudioPanelHit::Slider
        );
        assert_eq!(
            audio_panel_hit(&layout, layout.pct.0 + 4.0, layout.pct.1 + 4.0),
            AudioPanelHit::None,
            "the percentage label is display-only"
        );
        assert_eq!(
            audio_panel_hit(&layout, layout.mute_output.0 + 4.0, layout.mute_output.1 + 4.0),
            AudioPanelHit::MuteOutput
        );
        assert_eq!(
            audio_panel_hit(&layout, layout.mute_mic_switch.0 + 2.0, layout.mute_mic_switch.1 + 2.0),
            AudioPanelHit::MuteMic
        );
        assert_eq!(
            audio_panel_hit(&layout, 5.0, 5.0),
            AudioPanelHit::None,
            "the strip is not the panel"
        );
    }

    #[test]
    fn media_card_geometry_hit_tests_and_reserved_surface() {
        // F11 T4: the card's reserved geometry sits below the status line,
        // inside the panel's fixed rect — the card's PRESENCE varies with
        // the displayed player, the surface never does (F10 convention).
        let layout = layout_audio_panel((1440.0, 40.0));
        for rect in [
            layout.artwork,
            layout.media_title,
            layout.media_artists,
            layout.btn_previous,
            layout.btn_play,
            layout.btn_next,
        ] {
            let (x, y, w, h) = rect;
            assert!(
                x >= layout.rect.0 && x + w <= layout.rect.0 + layout.rect.2,
                "card column inside the panel"
            );
            assert!(
                y >= layout.status.1 + AUDIO_STATUS_H,
                "card sits below the reserved status line"
            );
            assert!(y + h <= layout.rect.1 + layout.rect.3, "card inside the fixed height");
        }
        // Three distinct buttons on one row.
        assert_eq!(layout.btn_previous.1, layout.btn_play.1);
        assert_eq!(layout.btn_play.1, layout.btn_next.1);
        assert_ne!(layout.btn_previous, layout.btn_play);
        assert_ne!(layout.btn_play, layout.btn_next);

        // Hit tests: the three buttons hit; artwork, title and artists
        // are display-only.
        let (px, py) = at(layout.btn_previous, 8.0, 8.0);
        assert_eq!(audio_panel_hit(&layout, px as f32, py as f32), AudioPanelHit::MediaPrevious);
        let (px, py) = at(layout.btn_play, 8.0, 8.0);
        assert_eq!(
            audio_panel_hit(&layout, px as f32, py as f32),
            AudioPanelHit::MediaPlayPause
        );
        let (px, py) = at(layout.btn_next, 8.0, 8.0);
        assert_eq!(audio_panel_hit(&layout, px as f32, py as f32), AudioPanelHit::MediaNext);
        let (ax, ay) = at(layout.artwork, 20.0, 20.0);
        assert_eq!(
            audio_panel_hit(&layout, ax as f32, ay as f32),
            AudioPanelHit::None,
            "the artwork square is display-only"
        );
        let (tx, ty) = at(layout.media_title, 4.0, 8.0);
        assert_eq!(
            audio_panel_hit(&layout, tx as f32, ty as f32),
            AudioPanelHit::None,
            "the title line is display-only"
        );
    }

    /// Counts pixels of one (r,g,b) triple inside a logical rect.
    fn ink_in(pixmap: &Pixmap, rect: Rect, rgb: [u8; 3]) -> usize {
        let (x, y, w, h) = rect;
        (x as u32..(x + w) as u32)
            .flat_map(|px| (y as u32..(y + h) as u32).map(move |py| (px, py)))
            .filter(|(px, py)| {
                pixmap.pixel(*px, *py).is_some_and(|p| {
                    [p.red(), p.green(), p.blue()] == rgb && p.alpha() > 0
                })
            })
            .count()
    }

    /// Counts pixels that differ from the panel background inside a
    /// logical rect (text and dimmed glyphs blend over the pill, so an
    /// exact triple would never match — the same predicate the status
    /// line test uses).
    fn any_ink(pixmap: &Pixmap, rect: Rect, bg: [u8; 3]) -> usize {
        let (x, y, w, h) = rect;
        (x as u32..(x + w) as u32)
            .flat_map(|px| (y as u32..(y + h) as u32).map(move |py| (px, py)))
            .filter(|(px, py)| {
                pixmap
                    .pixel(*px, *py)
                    .is_some_and(|p| [p.red(), p.green(), p.blue()] != bg)
            })
            .count()
    }

    fn media_card() -> crate::media_panel::MediaCardModel {
        let mut art = Pixmap::new(8, 8).expect("pixmap");
        art.data_mut().fill(255);
        crate::media_panel::MediaCardModel {
            identity: "spotify".into(),
            owner: ":1.42".into(),
            status: crate::media::PlaybackStatus::Playing,
            title: "Song".into(),
            artists: "Artist".into(),
            art_url: "https://cdn.example/cover.png".into(),
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            art: Some(std::sync::Arc::new(art)),
        }
    }

    #[test]
    fn media_card_draws_artwork_controls_and_the_placeholder() {
        let theme = config().theme;
        let fg = rgba(theme.fg);
        let fg3 = [fg[0], fg[1], fg[2]];
        let bg = rgba(theme.bg);
        let bg3 = [bg[0], bg[1], bg[2]];

        // A displayed card draws its artwork, both text lines and every
        // enabled glyph in the card's reserved rects.
        let (pixmap, layout) = draw_audio_panel_of(
            live(),
            AudioPanelModel { slider_drag: None, status: None, media_status: None, media: Some(media_card()) },
            false,
        );
        let panel = layout.audio_panel.expect("panel");
        assert!(ink_in(&pixmap, panel.artwork, [255, 255, 255]) > 0, "decoded artwork draws");
        assert!(any_ink(&pixmap, panel.media_title, bg3) > 0, "title draws");
        assert!(any_ink(&pixmap, panel.media_artists, bg3) > 0, "artists draw dimmed");
        for rect in [panel.btn_previous, panel.btn_play, panel.btn_next] {
            assert!(ink_in(&pixmap, rect, fg3) > 0, "enabled glyph draws");
        }

        // The same card with nothing loaded: ink in the square WITHOUT
        // the decoded image — the dimmed note placeholder — never a
        // stale or invented image (S3).
        let fallback = crate::media_panel::MediaCardModel { art: None, ..media_card() };
        let (pixmap, layout) = draw_audio_panel_of(
            live(),
            AudioPanelModel { slider_drag: None, status: None, media_status: None, media: Some(fallback) },
            false,
        );
        let panel = layout.audio_panel.expect("panel");
        assert_eq!(
            ink_in(&pixmap, panel.artwork, [255, 255, 255]),
            0,
            "no decoded image may appear"
        );
        assert!(any_ink(&pixmap, panel.artwork, bg3) > 0, "the placeholder note draws");

        // A capability the player does not advertise draws a dimmed glyph
        // (no full-bright claim) on its chip.
        let mut limited = media_card();
        limited.can_go_previous = false;
        let (pixmap, layout) = draw_audio_panel_of(
            live(),
            AudioPanelModel { slider_drag: None, status: None, media_status: None, media: Some(limited) },
            false,
        );
        let panel = layout.audio_panel.expect("panel");
        assert_eq!(
            ink_in(&pixmap, panel.btn_previous, fg3),
            0,
            "a missing capability never draws the full-bright glyph"
        );
        assert!(any_ink(&pixmap, panel.btn_previous, bg3) > 0, "the chip still draws, dimmed");

        // No card: the dimmed placeholder line draws where the artwork
        // would be; buttons draw dimmed chips with no full-bright glyph.
        let (pixmap, layout) =
            draw_audio_panel_of(live(), AudioPanelModel { slider_drag: None, status: None, media_status: None, media: None }, false);
        let panel = layout.audio_panel.expect("panel");
        assert!(
            any_ink(&pixmap, panel.artwork, bg3) > 0,
            "the «Sin reproducción activa» line draws"
        );
        for rect in [panel.btn_previous, panel.btn_play, panel.btn_next] {
            assert_eq!(ink_in(&pixmap, rect, fg3), 0, "idle buttons claim nothing");
        }
    }

    #[test]
    fn media_status_line_takes_the_row_over_the_audio_line() {
        // Verification: the single reserved row shows whichever transport
        // outcome failed MOST RECENTLY — with both lines set the drawn
        // row is exactly the media line's (the audio line was replaced,
        // never mixed), and the audio line still draws when alone.
        let row_pixels = |panel_model: AudioPanelModel| -> Vec<u8> {
            let (pixmap, layout) = draw_audio_panel_of(live(), panel_model, false);
            let (sx, sy, sw, sh) = layout.audio_panel.expect("panel").status;
            let mut bytes = Vec::new();
            for y in sy as u32..(sy + sh) as u32 {
                for x in sx as u32..(sx + sw) as u32 {
                    if let Some(p) = pixmap.pixel(x, y) {
                        bytes.extend_from_slice(&[p.red(), p.green(), p.blue(), p.alpha()]);
                    }
                }
            }
            bytes
        };
        let media_only = AudioPanelModel {
            slider_drag: None,
            status: None,
            media_status: Some("media failed".into()),
            media: None,
        };
        let both = AudioPanelModel {
            slider_drag: None,
            status: Some("audio failed".into()),
            media_status: Some("media failed".into()),
            media: None,
        };
        let audio_only = AudioPanelModel {
            slider_drag: None,
            status: Some("audio failed".into()),
            media_status: None,
            media: None,
        };
        let empty = AudioPanelModel { slider_drag: None, status: None, media_status: None, media: None };
        assert_eq!(
            row_pixels(both.clone()),
            row_pixels(media_only),
            "with both lines set the row IS the media line"
        );
        assert_ne!(
            row_pixels(both),
            row_pixels(audio_only.clone()),
            "the row is not the audio line when the media line is present"
        );
        assert_ne!(row_pixels(audio_only), row_pixels(empty), "the audio line still draws when alone");
    }

    #[test]
    fn media_card_texts_fit_the_measured_column() {
        // Verification: the 40-char bound bounds the STRING, not the
        // DRAWN width (the L9 island finding, same class). The card's
        // text column ends at the panel's inner right edge — a wide
        // title or artists line must be fitted to the MEASURED column,
        // never overflow it. The predicate diffs against a CONTROL
        // frame drawn with empty texts: any pixel that changes when the
        // texts are added, right of the column edge, is text ink (this
        // isolates the text from the pill background, border and the
        // transparent canvas alike).
        let bg = rgba(config().theme.bg);
        let bg3 = [bg[0], bg[1], bg[2]];
        let panel_of = |texts: (String, String)| {
            let mut card = media_card();
            card.title = texts.0;
            card.artists = texts.1;
            draw_audio_panel_of(
                live(),
                AudioPanelModel {
                    slider_drag: None,
                    status: None,
                    media_status: None,
                    media: Some(card),
                },
                false,
            )
        };
        let (text_pixmap, layout) = panel_of(("M".repeat(40), "M".repeat(40)));
        let (control_pixmap, _) = panel_of((String::new(), String::new()));
        let panel = layout.audio_panel.expect("panel");
        // The fitted lines still draw inside the column.
        assert!(any_ink(&text_pixmap, panel.media_title, bg3) > 0, "the fitted title draws");
        assert!(any_ink(&text_pixmap, panel.media_artists, bg3) > 0, "the fitted artists draw");
        let right_edge = (panel.media_title.0 + panel.media_title.2) as u32;
        for (row, rect) in [
            ("title", panel.media_title),
            ("artists", panel.media_artists),
        ] {
            for y in rect.1 as u32..(rect.1 + rect.3) as u32 {
                for x in (right_edge + 2)..(right_edge + 100).min(text_pixmap.width()) {
                    let tp = text_pixmap.pixel(x, y);
                    let cp = control_pixmap.pixel(x, y);
                    assert!(
                        tp == cp,
                        "{row} text overflows the measured column at {x},{y} (text {tp:?} vs control {cp:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn media_island_gives_the_bar_a_per_item_click_rect() {
        // F11 T4: the media item lands in BarLayout::media — the control
        // center opener. Per-item rects, never the whole island: modules
        // can share an island with the clock or workspaces.
        let config = config();
        let mut engine = TextEngine::new();
        let mut playing = test_model();
        playing.media = vec![media::PlayerState {
            identity: "spotify".into(),
            status: media::PlaybackStatus::Playing,
            track: media::TrackMeta { title: "Song".into(), ..Default::default() },
            ..Default::default()
        }];
        let (islands, hit) = layout_frame(800.0, &mut engine, &playing, &config);
        let island = islands
            .iter()
            .find(|i| i.modules == vec!["media"])
            .expect("playing player shows the island");
        let IslandItem::Media { rect, .. } = &island.items[0] else {
            panic!("expected the media item");
        };
        assert_eq!(hit.media.len(), 1);
        let r = hit.media[0];
        assert_eq!((r.0, r.1, r.2, r.3), (rect.x, rect.y, rect.width, rect.height));

        // Idle bar: no island, no click rect (nothing opens).
        let (_, idle_hit) = layout_frame(800.0, &mut engine, &test_model(), &config);
        assert!(idle_hit.media.is_empty());
    }

    #[test]
    fn audio_panel_disabled_rows_carry_no_state() {
        // Unavailable output: slider and row disabled, no value, no claim.
        assert_eq!(slider_display(false, Some(0.5), None), (false, None));
        assert_eq!(
            mute_row_display(false, false, false),
            MuteRowDisplay { enabled: false, muted: None }
        );
        // Lost stream (R1-1): a stale mic must not claim "muted" — even
        // though the last snapshot says so.
        assert_eq!(
            mute_row_display(true, true, true),
            MuteRowDisplay { enabled: false, muted: None },
            "a stale mic is unknown, never a privacy promise"
        );
        // Available and current: the real state shows and the row acts.
        assert_eq!(
            mute_row_display(true, true, false),
            MuteRowDisplay { enabled: true, muted: Some(true) }
        );
        // While dragging, the UI-local value wins over the snapshot.
        assert_eq!(slider_display(true, Some(0.75), Some(0.4)), (true, Some(0.4)));
        assert_eq!(slider_display(true, Some(0.75), None), (true, Some(0.75)));
        // The drag value clamps to the groove.
        let groove = (100.0, 0.0, 50.0, 4.0);
        assert_eq!(audio_slider_fraction(90.0, groove), 0.0);
        assert_eq!(audio_slider_fraction(200.0, groove), 1.0);
        assert!((audio_slider_fraction(125.0, groove) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn audio_panel_switches_show_state_only_when_it_exists() {
        let theme = config().theme;
        let accent = rgba(theme.accent);
        let accent3 = [accent[0], accent[1], accent[2]];
        let is_accent = |p: &Pixmap, x: u32, y: u32| {
            p.pixel(x, y).is_some_and(|px| [px.red(), px.green(), px.blue()] == accent3)
        };

        // Muted, available output: the switch truthfully draws on.
        let mut s = live();
        s.output.muted = true;
        let (pixmap, layout) = draw_audio_panel_of(
            s,
            AudioPanelModel { slider_drag: None, status: None, media_status: None, media: None },
            false,
        );
        let panel = layout.audio_panel.expect("open panel gets a layout");
        let (sx, sy, _sw, sh) = panel.mute_output_switch;
        assert!(
            is_accent(&pixmap, (sx + 6.0) as u32, (sy + sh / 2.0) as u32),
            "a muted device draws its switch on"
        );

        // Unavailable output: the same probe is NOT the accent — a
        // disabled control never claims a state (S2: never retry).
        let mut gone = live();
        gone.output = audio::DeviceState::default();
        let (pixmap, layout) = draw_audio_panel_of(
            gone,
            AudioPanelModel { slider_drag: None, status: None, media_status: None, media: None },
            false,
        );
        let panel = layout.audio_panel.expect("panel");
        let (sx, sy, _sw, sh) = panel.mute_output_switch;
        assert!(
            !is_accent(&pixmap, (sx + 6.0) as u32, (sy + sh / 2.0) as u32),
            "a disabled row must not draw the on state"
        );

        // Stale mic (R1-1): the switch claims nothing, and the chip drops
        // the mute slash — dimmed glyph, no privacy promise.
        let mut s = live();
        s.mic.muted = true;
        let (pixmap, layout) = draw_audio_panel_of(
            s,
            AudioPanelModel { slider_drag: None, status: None, media_status: None, media: None },
            true,
        );
        let panel = layout.audio_panel.expect("panel");
        let (sx, sy, sw, sh) = panel.mute_mic_switch;
        assert!(
            !is_accent(&pixmap, (sx + sw - 6.0) as u32, (sy + sh / 2.0) as u32),
            "a stale mic must not draw the muted-on switch"
        );
        let fg = rgba(theme.fg);
        let fg3 = [fg[0], fg[1], fg[2]];
        let bg = rgba(theme.bg);
        let bg3 = [bg[0], bg[1], bg[2]];
        let (x, y) = at(layout.audio[1].0, 8.0, 5.0);
        let px = pixmap.pixel(x, y).expect("pixel");
        assert_ne!([px.red(), px.green(), px.blue()], fg3, "the stale mic chip dims");
        let (x, y) = at(layout.audio[1].0, 3.0, 3.0);
        let px = pixmap.pixel(x, y).expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], bg3, "the stale mic draws no slash");
    }

    #[test]
    fn audio_panel_draws_the_write_failure_status_line() {
        // A WriteFailed line renders in the reserved status row; nothing
        // else draws there when the panel has no status.
        let bg = rgba(config().theme.bg);
        let bg3 = [bg[0], bg[1], bg[2]];
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.audio_panel = Some(AudioPanelModel {
            slider_drag: None,
            status: Some("No se pudo aplicar a salida: boom".into()),
            media_status: None,
            media: None,
        });
        let mut pixmap = Pixmap::new(1440, audio_panel_surface_height(40)).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);
        let panel = layout.audio_panel.expect("panel");
        let (sx, sy, sw, sh) = panel.status;
        let ink = (sx as u32..(sx + sw) as u32)
            .filter(|x| {
                (sy as u32..(sy + sh) as u32)
                    .any(|y| {
                        pixmap
                            .pixel(*x, y)
                            .is_some_and(|p| p.alpha() > 0 && [p.red(), p.green(), p.blue()] != bg3)
                    })
            })
            .count();
        assert!(ink > 0, "the status line draws its text");
    }

    #[test]
    fn text_buffer_reuse_survives_repeated_measures_and_draws() {
        // F15 T10 S5: the hot path (every chip label, the clock, panel
        // text) used to build a fresh cosmic-text Buffer per call — about
        // 3.4-3.6 KB and ~20 allocations each. The engine must reuse one
        // scratch buffer across calls.
        let mut engine = TextEngine::new();
        let spec = TextSpec { family: "Noto Sans", size: 12.0, line_height: 16.0 };
        let mut pixmap = Pixmap::new(64, 24).expect("pixmap");

        let before = crate::perf_alloc::snapshot();
        for _ in 0..200 {
            engine.measure("12", spec, 1.0);
            engine.draw_text(&mut pixmap, "12", 2.0, 2.0, spec, 1.0, [0, 0, 0, 255]);
        }
        let churn = crate::perf_alloc::delta(before, crate::perf_alloc::snapshot());

        // One pooled buffer: the engine's own Buffer churn is gone. The
        // floor is cosmic-text's internal per-call allocations (the
        // String copy + spans Vec in set_text, the line layout Vecs on
        // every reshape) plus the glyph coverage Vec in raster.rs — both
        // outside this unit's edit surfaces. Bounds: RED measured 9,813
        // chunks / ~1,413,000 bytes (fresh Buffer per call); GREEN
        // measures 6,224 / 443,435.
        assert!(churn.count <= 7_000, "200 text calls allocated {} chunks", churn.count);
        assert!(churn.bytes <= 1_000_000, "200 text calls allocated {} bytes", churn.bytes);
    }

    #[test]
    fn warm_bar_frames_stop_churning_per_draw_buffers() {
        // F15 T10 S5: a warm frame (same inputs, engine already shaped
        // this bar) must not rebuild per-draw scratch: no fresh text
        // Buffers, no fresh island-kind vectors.
        let mut engine = TextEngine::new();
        let model = test_model();
        let config = config();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        draw_bar(&mut pixmap, &mut engine, &model, &config, 1.0);

        let mut pixmap2 = Pixmap::new(400, 40).expect("pixmap");
        let warm = {
            let before = crate::perf_alloc::snapshot();
            draw_bar(&mut pixmap2, &mut engine, &model, &config, 1.0);
            crate::perf_alloc::delta(before, crate::perf_alloc::snapshot())
        };

        // Bounds: RED measured 531 chunks / 214,202 bytes (fresh text
        // Buffers and kinds vectors every frame); GREEN measures 448 /
        // 177,960. The remainder is the draw's owned output (the fresh
        // BarLayout main stores for hit-testing) plus layout.rs and
        // raster.rs internals, both outside this unit's surfaces.
        assert!(warm.count <= 480, "warm frame allocated {} chunks", warm.count);
        assert!(warm.bytes <= 205_000, "warm frame allocated {} bytes", warm.bytes);
    }

    #[test]
    fn warm_frames_render_identical_pixels() {
        // No behavior change: a warm frame's pixels equal the cold
        // frame's exactly (the pooled scratch never leaks state).
        let mut engine = TextEngine::new();
        let model = test_model();
        let config = config();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        draw_bar(&mut pixmap, &mut engine, &model, &config, 1.0);
        let mut pixmap2 = Pixmap::new(400, 40).expect("pixmap");
        draw_bar(&mut pixmap2, &mut engine, &model, &config, 1.0);
        assert_eq!(pixmap.data(), pixmap2.data(), "warm frame must render identical pixels");
    }

    #[test]
    fn draw_bar_keeps_empty_areas_transparent() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &test_model(), &config(), 1.0);

        // Cluster sane and centered (F9: the bell island rides on the
        // right; F10: the audio chips follow it, so the cluster's right
        // edge is the last audio chip + island padding — falling back to
        // the bell island when a config has no audio module).
        assert_eq!((layout.time_pill.1), 5.0);
        let centered_left = layout.ws_pill.0;
        let right_edge = layout
            .audio
            .last()
            .map(|(r, _)| r.0 + r.2 + 14.0) // + island right padding
            .or(layout.bell.map(|b| b.0 + b.2 + 14.0))
            .unwrap_or(layout.time_pill.0 + layout.time_pill.2);
        let centered_right = 400.0 - right_edge;
        assert!(
            (centered_left - centered_right).abs() < 2.0,
            "not centered: ws {:?} time {:?}",
            layout.ws_pill,
            layout.time_pill
        );

        // Pill background present inside the time island.
        let inside = pixmap
            .pixel((layout.time_pill.0 + layout.time_pill.2 - 10.0) as u32, (layout.time_pill.1 + 15.0) as u32)
            .expect("pixel");
        assert_eq!([inside.red(), inside.green(), inside.blue(), inside.alpha()], TOKYO_NIGHT.bg);

        // Far-left canvas stays fully transparent (no bar background fill).
        let corner = pixmap.pixel(2, 2).expect("pixel");
        assert_eq!(corner.alpha(), 0, "bar background must be transparent");
    }

    #[test]
    fn draw_bar_draws_focused_chip_with_accent() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &test_model(), &config(), 1.0);

        // Solid accent inside the chip, clear of corners and the glyph.
        let theme = config().theme;
        let chip_x = layout.ws_pill.0 + theme.island.ws_padding;
        let chip_y = layout.ws_pill.1 + (theme.island.height - theme.chip.height) / 2.0;
        let px = pixmap.pixel((chip_x + 6.0) as u32, (chip_y + 6.0) as u32).expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], [122, 162, 247]);
    }

    #[test]
    fn draw_bar_draws_urgent_chip_dot() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let mut model = test_model();
        model.workspaces[1].urgent = true;
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);

        // Chip 2 is the urgent non-focused one: a dot in the urgent color
        // sits under its label.
        let theme = config().theme;
        let chip1_x = layout.ws_pill.0 + theme.island.ws_padding;
        let chip2_x = chip1_x + theme.chip.width + theme.chip.gap;
        let chip_y = layout.ws_pill.1 + (theme.island.height - theme.chip.height) / 2.0;
        let urgent = rgba(theme.urgent);
        let urgent = [urgent[0], urgent[1], urgent[2]];
        let dot_area = |x0: f32, y0: f32| {
            let mut hits = 0;
            for py in (y0 as u32 + (theme.chip.height as u32) - 6)
                ..(y0 as u32 + theme.chip.height as u32)
            {
                for px in x0 as u32..(x0 as u32 + theme.chip.width as u32) {
                    if let Some(p) = pixmap.pixel(px, py) {
                        if [p.red(), p.green(), p.blue()] == urgent {
                            hits += 1;
                        }
                    }
                }
            }
            hits
        };
        assert!(dot_area(chip2_x, chip_y) > 4, "expected urgent dot pixels in chip 2");
        assert_eq!(dot_area(chip1_x, chip_y), 0, "chip 1 must stay dot-free");
    }

    #[test]
    fn draw_bar_draws_focused_app_icon_in_its_slot() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let mut model = test_model();
        model.focused_app = "Firefox".into();
        let mut icon = Pixmap::new(4, 4).expect("icon");
        icon.data_mut().fill(255);
        model.focused_app_icon = Some(icon);
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);

        let (px, py, pw, ph) = layout.app_pill.expect("app pill");
        // F7 icon-only: the icon is CENTERED in the pill (no text slot),
        // so the white pixels must sit in the central 16px band.
        let icon_x = px + (pw - 16.0) / 2.0;
        let white = |p: tiny_skia::PremultipliedColorU8| p.red() >= 250 && p.alpha() > 200;
        let hits_at = |x0: f32| -> u32 {
            let mut n = 0;
            for x in (x0 as u32)..((x0 + 16.0) as u32) {
                for y in ((py as f32 + (ph - 16.0) / 2.0) as u32)
                    ..((py as f32 + (ph + 16.0) / 2.0) as u32)
                {
                    if let Some(p) = pixmap.pixel(x, y) {
                        if white(p) {
                            n += 1;
                        }
                    }
                }
            }
            n
        };
        let centered = hits_at(icon_x);
        assert!(centered > 50, "expected icon pixels centered, got {centered}");
        // The old left-padded slot must stay empty: probe LEFT of the
        // centered icon's start (icon begins at (pw-16)/2 = 14 = padding).
        let mut left_hits = 0;
        for x in (px as u32 + 8)..(icon_x as u32) {
            for y in ((py as f32 + (ph - 16.0) / 2.0) as u32)
                ..((py as f32 + (ph + 16.0) / 2.0) as u32)
            {
                if let Some(p) = pixmap.pixel(x, y) {
                    if white(p) {
                        left_hits += 1;
                    }
                }
            }
        }
        assert_eq!(left_hits, 0, "icon must not be left-aligned");

        // Without an icon the icon slot stays empty (the text starts at
        // text_padding=14, so keep the probe inside [pad, pad+6)).
        let mut pixmap2 = Pixmap::new(400, 40).expect("pixmap");
        let mut model2 = test_model();
        model2.focused_app = "Firefox".into();
        draw_bar(&mut pixmap2, &mut engine, &model2, &config(), 1.0);
        let mut icon_hits = 0;
        for x in (px as u32 + 8)..(px as u32 + 14) {
            for y in ((py as f32 + (ph - 16.0) / 2.0) as u32)..((py as f32 + (ph + 16.0) / 2.0) as u32)
            {
                if let Some(p) = pixmap2.pixel(x, y) {
                    if white(p) {
                        icon_hits += 1;
                    }
                }
            }
        }
        assert_eq!(icon_hits, 0, "no icon slot pixels without an icon");
    }

    #[test]
    fn calendar_grid_december_2026_starts_tuesday() {
        let grid = calendar_grid(2026, 12);
        assert_eq!(grid.len(), 5);
        assert_eq!(
            grid[0],
            vec![None, Some(1), Some(2), Some(3), Some(4), Some(5), Some(6)]
        );
        assert_eq!(
            grid[4],
            vec![Some(28), Some(29), Some(30), Some(31), None, None, None]
        );
        // February 2027: 28 days starting Monday → exactly 4 full rows.
        let feb = calendar_grid(2027, 2);
        assert_eq!(feb.len(), 4);
        assert_eq!(feb[0][0], Some(1));
        assert_eq!(feb[3][6], Some(28));
    }

    #[test]
    fn center_layout_clamps_rows_and_hit_tests() {
        let layout = layout_notification_center((420.0, 1000.0), 9);
        assert_eq!(layout.rows.len(), CENTER_MAX_ROWS, "nine rows clamp to six");
        let footer = layout.footer.expect("footer with rows");

        let (sx, sy, _sw, _sh) = layout.dnd_switch;
        assert_eq!(center_hit(&layout, sx + 2.0, sy + 2.0), CenterHit::Dnd);
        assert_eq!(
            center_hit(&layout, footer.0 + footer.2 / 2.0, footer.1 + footer.3 / 2.0),
            CenterHit::Clear
        );
        assert_eq!(
            center_hit(&layout, layout.rows[0].0 + 4.0, layout.rows[0].1 + 4.0),
            CenterHit::Row(0)
        );
        assert_eq!(center_hit(&layout, 5.0, 5.0), CenterHit::None, "the strip is not the panel");

        // Empty history: no footer, one placeholder row.
        let empty = layout_notification_center((420.0, 1000.0), 0);
        assert!(empty.footer.is_none());
        assert_eq!(empty.rows.len(), 1);
    }

    #[test]
    fn popup_carries_the_month_calendar() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.today = Some((2026, 12, 26));
        let layout = layout_frame(1440.0, &mut engine, &model, &config()).1;
        let popup = layout.popup.expect("popup");
        let cal = popup.calendar.expect("calendar");
        assert_eq!(cal.label, "diciembre 2026");
        // Dec 1 2026 is a Tuesday: one leading blank, 31 days, 5 rows.
        assert_eq!(cal.cells.len(), 5);
        assert_eq!(cal.cells[0][0].1, None);
        assert_eq!(cal.cells[0][1].1, Some(1));
        assert_eq!(cal.cells[4][3].1, Some(31));
        // The 26th is row 3, col 5 (row 3 runs 21..=27).
        assert_eq!(cal.today, Some((3, 5)));
        // The popout grew to carry it (POPUP_H = 108 + gap + CALENDAR_H).
        assert_eq!(popup.rect.3, 278.0);
        // No date → no calendar.
        let mut model2 = test_model();
        model2.popup_open = true;
        let layout2 = layout_frame(1440.0, &mut engine, &model2, &config()).1;
        assert!(layout2.popup.expect("popup2").calendar.is_none());
    }

    #[test]
    fn text_is_rendered_inside_time_island() {
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &test_model(), &config(), 1.0);
        let (cx, cy, cw, _ch) = (layout.time_pill.0, layout.time_pill.1, layout.time_pill.2, layout.time_pill.3);
        let mut text_px = 0;
        for py in (cy as u32 + 4)..(cy as u32 + 26) {
            for px in (cx as u32 + 10)..(cx as u32 + cw as u32 - 10) {
                if let Some(p) = pixmap.pixel(px, py) {
                    let rgba = [p.red(), p.green(), p.blue()];
                    if rgba != [TOKYO_NIGHT.bg[0], TOKYO_NIGHT.bg[1], TOKYO_NIGHT.bg[2]]
                        && rgba != [TOKYO_NIGHT.hover[0], TOKYO_NIGHT.hover[1], TOKYO_NIGHT.hover[2]]
                        && p.alpha() > 0
                    {
                        text_px += 1;
                    }
                }
            }
        }
        assert!(text_px > 30, "expected text pixels in time island, got {text_px}");
    }

    #[test]
    fn popup_layout_clamps_and_hit_tests() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.brightness = 100.0;

        // Panel is centered under the time island, clamped to [8, width-246].
        let bar_w = 1440.0;
        let layout = layout_frame(bar_w, &mut engine, &model, &config()).1;
        let popup = layout.popup.expect("popup layout");
        let want_x = (layout.time_pill.0 + layout.time_pill.2 / 2.0 - POPUP_W / 2.0)
            .clamp(8.0, bar_w - POPUP_W - 8.0);
        assert_eq!(popup.rect, (want_x, 48.0, 238.0, 278.0));

        // A narrow bar forces the right clamp (cluster stays centered).
        let narrow = layout_frame(400.0, &mut engine, &model, &config()).1;
        let np = narrow.popup.expect("popup");
        let want_x_narrow = (narrow.time_pill.0 + narrow.time_pill.2 / 2.0 - POPUP_W / 2.0)
            .clamp(8.0, 400.0 - POPUP_W - 8.0);
        assert_eq!(np.rect.0, want_x_narrow);

        // Slider at 100%: handle sits at the right end of the groove.
        assert!(popup.handle_cx > popup.groove.0 + popup.groove.2 * 0.9);

        // Slider value mapping: groove start -> 20, end -> 100, continuous
        // (F13 T1 S1: the old coarse 5% steps are gone). Compare with an
        // epsilon: pure f32 arithmetic near the groove ends carries ~1e-5
        // division noise, which the old snapping used to mask.
        let near = |a: f32, b: f32| (a - b).abs() < 1e-3;
        let gx = popup.groove.0;
        let gw = popup.groove.2;
        assert!(near(popup.slider_value_at(gx), 20.0));
        assert!(near(popup.slider_value_at(gx + gw), 100.0));
        assert!(near(popup.slider_value_at(gx + gw * 0.5), 60.0));
        assert!(near(popup.slider_value_at(gx + gw * 0.13), 30.4), "continuous, no 5% steps");
        // The drag survives pointer movement outside the track: clamped,
        // never a wrong value from stale coordinates.
        assert!(near(popup.slider_value_at(gx - 50.0), 20.0));
        assert!(near(popup.slider_value_at(gx + gw + 50.0), 100.0));

        // Buttons: five in one row (four power actions + gear), centered;
        // hit test inside first, last and the gear.
        assert_eq!(popup.buttons.len(), 5);
        let (bx, by, bw, bh) = popup.buttons[0];
        assert_eq!(popup.button_at(bx + bw / 2.0, by + bh / 2.0), Some(0));
        let (lx, ly, lw, lh) = popup.buttons[3];
        assert_eq!(popup.button_at(lx + lw / 2.0, ly + lh / 2.0), Some(3));
        let gear = popup.gear_button();
        assert_eq!(
            popup.button_at(gear.0 + gear.2 / 2.0, gear.1 + gear.3 / 2.0),
            Some(GEAR_BUTTON)
        );
        assert_eq!(popup.button_at(bx - 1.0, by + 1.0), None);

        // The five buttons share the row without overlapping and stay inside
        // the popout.
        for pair in popup.buttons.windows(2) {
            assert!(pair[0].0 + pair[0].2 <= pair[1].0, "buttons overlap: {:?}", pair);
        }
        for b in popup.buttons {
            assert!(rect_contains(popup.rect, b.0 + 1.0, b.1 + 1.0));
        }
    }

    #[test]
    fn popup_is_drawn_when_open() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);
        let popup = layout.popup.expect("popup");

        // Panel bg present in the bottom margin, clear of the button row.
        let mid = (
            (popup.rect.0 + popup.rect.2 / 2.0) as u32,
            (popup.rect.1 + popup.rect.3 - 6.0) as u32,
        );
        let px = pixmap.pixel(mid.0, mid.1).expect("pixel");
        assert_eq!(
            [px.red(), px.green(), px.blue()],
            [TOKYO_NIGHT.bg[0], TOKYO_NIGHT.bg[1], TOKYO_NIGHT.bg[2]]
        );
    }

    #[test]
    fn popup_paints_with_the_active_theme_not_a_fixed_palette() {
        // Caelestia Ink: a LIGHT surface. A popup still painted from the
        // Tokyo Night const would put a dark panel on the paper bar — the
        // F4-era bypass this test pins shut.
        let default = config();
        let mut theme = default.theme.clone();
        theme.bg = Rgba::rgb(0xfc, 0xf5, 0xf3);
        theme.fg = Rgba::rgb(0x25, 0x1b, 0x1a);
        theme.accent = Rgba::rgb(0x8a, 0x41, 0x36);
        theme.hover = Rgba::rgb(0xf1, 0xdc, 0xd8);
        theme.card = Rgba::rgb(0xf8, 0xe7, 0xe4);
        theme.muted = Rgba::rgb(0x76, 0x62, 0x5f);
        theme.on_accent = Rgba::rgb(0xff, 0xf8, 0xf6);
        let config = BarConfig { document: default.document, theme };
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.today = Some((2026, 12, 25));
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config, 1.0);
        let popup = layout.popup.expect("popup");

        // The panel surface itself: the ACTIVE bg (ink paper).
        let px = pixmap
            .pixel(
                (popup.rect.0 + popup.rect.2 / 2.0) as u32,
                (popup.rect.1 + popup.rect.3 - 6.0) as u32,
            )
            .expect("pixel");
        assert_eq!(
            [px.red(), px.green(), px.blue()],
            [0xfc, 0xf5, 0xf3],
            "popup surface follows the active theme"
        );

        // Calendar weekday initials: secondary ink (muted), never the hover
        // fill — #f1dcd8 on #fcf5f3 paper would be invisible.
        let cal = popup.calendar.expect("calendar");
        let mut muted_px = 0;
        for (rx, ry, rw, rh) in cal.weekdays {
            for y in (ry as u32)..((ry + rh) as u32) {
                for x in (rx as u32)..((rx + rw) as u32) {
                    if let Some(p) = pixmap.pixel(x, y) {
                        if [p.red(), p.green(), p.blue()] == [0x76, 0x62, 0x5f] && p.alpha() > 0 {
                            muted_px += 1;
                        }
                    }
                }
            }
        }
        assert!(muted_px >= 2, "weekday initials draw in muted ink, got {muted_px}");
    }

    #[test]
    fn glyph_fallback_verifies_every_rung_and_climbs_to_black_or_white() {
        // R3-001: the halfway mix is VERIFIED, not assumed. Mid rung:
        // white card, fg #808080 — raw and 50% stay under 3:1, the stronger
        // mix holds. End rung: fg #cccccc reads ~1.6:1 on its own card, so
        // the glyph ends on opaque black/white.
        let theme = theme::Theme::from_toml(
            "[tokens]\nbg = \"#ffffff\"\nfg = \"#808080\"\nhover = \"#ffffff\"\n",
        )
        .expect("gray theme resolves");
        let glyph = glyph_color(REBOOT_COLOR, &theme);
        assert!(contrast_ratio(glyph, rgba(theme.card)) >= 3.0, "mid rung under the floor");
        assert_ne!(glyph, mix(REBOOT_COLOR, rgba(theme.fg), 0.5), "50% was under too");
        let theme = theme::Theme::from_toml(
            "[tokens]\nbg = \"#ffffff\"\nfg = \"#cccccc\"\nhover = \"#ffffff\"\n",
        )
        .expect("white theme resolves");
        for fixed in [REBOOT_COLOR, POWER_COLOR] {
            let ratio = contrast_ratio(glyph_color(fixed, &theme), rgba(theme.card));
            assert!(ratio >= 3.0, "glyph ratio {ratio:.2}:1 below the floor");
            let glyph = glyph_color(fixed, &theme);
            assert!(
                glyph == [0, 0, 0, 255] || glyph == [255, 255, 255, 255],
                "fg fails on its own card: expected black/white, got {glyph:?}"
            );
        }
    }

    #[test]
    fn popup_reboot_and_power_glyphs_mix_toward_ink_on_light_cards() {
        // Verifier finding: the fixed Tokyo palette glyphs (#e0af68,
        // #f7768e) land at 1.67:1 and 2.21:1 on Caelestia Ink's card
        // #f8e7e4 — illegible. On a light card they must mix toward the
        // theme's ink; the raw palette colors never land there.
        let default = config();
        let mut theme = default.theme.clone();
        theme.bg = Rgba::rgb(0xfc, 0xf5, 0xf3);
        theme.fg = Rgba::rgb(0x25, 0x1b, 0x1a);
        theme.accent = Rgba::rgb(0x8a, 0x41, 0x36);
        theme.hover = Rgba::rgb(0xf1, 0xdc, 0xd8);
        theme.card = Rgba::rgb(0xf8, 0xe7, 0xe4);
        theme.muted = Rgba::rgb(0x76, 0x62, 0x5f);
        theme.on_accent = Rgba::rgb(0xff, 0xf8, 0xf6);
        let config = BarConfig { document: default.document, theme: theme.clone() };
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config, 1.0);
        let popup = layout.popup.expect("popup");
        let scan = |pixmap: &Pixmap, rect: (f32, f32, f32, f32), target: [u8; 4]| -> usize {
            let mut hits = 0;
            for y in (rect.1 as u32)..((rect.1 + rect.3) as u32) {
                for x in (rect.0 as u32)..((rect.0 + rect.2) as u32) {
                    if let Some(p) = pixmap.pixel(x, y) {
                        if [p.red(), p.green(), p.blue(), p.alpha()] == target {
                            hits += 1;
                        }
                    }
                }
            }
            hits
        };
        // The ink-mixed glyphs land (solid opaque fills, core stroke pixels).
        let mixed_reboot = mix(REBOOT_COLOR, rgba(theme.fg), 0.5);
        let mixed_power = mix(POWER_COLOR, rgba(theme.fg), 0.5);
        assert!(
            scan(&pixmap, popup.buttons[2], mixed_reboot) > 10,
            "reboot glyph draws ink-mixed on a light card"
        );
        assert!(
            scan(&pixmap, popup.buttons[3], mixed_power) > 10,
            "power glyph draws ink-mixed on a light card"
        );
        // And the raw Tokyo palette colors never appear there.
        assert_eq!(
            scan(&pixmap, popup.buttons[2], REBOOT_COLOR),
            0,
            "raw Tokyo reboot color on a light card"
        );
        assert_eq!(
            scan(&pixmap, popup.buttons[3], POWER_COLOR),
            0,
            "raw Tokyo power color on a light card"
        );
    }

    #[test]
    fn popup_reboot_and_power_glyphs_keep_the_dark_palette() {
        // PRESERVE: dark cards keep the fixed Tokyo palette glyphs verbatim.
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);
        let popup = layout.popup.expect("popup");
        let scan = |pixmap: &Pixmap, rect: (f32, f32, f32, f32), target: [u8; 4]| -> usize {
            let mut hits = 0;
            for y in (rect.1 as u32)..((rect.1 + rect.3) as u32) {
                for x in (rect.0 as u32)..((rect.0 + rect.2) as u32) {
                    if let Some(p) = pixmap.pixel(x, y) {
                        if [p.red(), p.green(), p.blue(), p.alpha()] == target {
                            hits += 1;
                        }
                    }
                }
            }
            hits
        };
        assert!(scan(&pixmap, popup.buttons[2], REBOOT_COLOR) > 10, "reboot keeps #e0af68");
        assert!(scan(&pixmap, popup.buttons[3], POWER_COLOR) > 10, "power keeps #f7768e");
    }

    #[test]
    fn button_hover_ring_is_accent() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.hover_button = Some(0);
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config(), 1.0);
        let popup = layout.popup.expect("popup");
        // The stroked ring is anti-aliased: count near-accent pixels around
        // the button's circle and require a visible ring.
        let (bx, by, bw, bh) = popup.buttons[0];
        let cx = bx + bw / 2.0;
        let cy = by + bh / 2.0;
        let ring_r = bw / 2.0 - 1.0;
        let mut ring_px = 0;
        for py in (by as u32 - 2)..(by as u32 + bh as u32 + 2) {
            for px in (bx as u32 - 2)..(bx as u32 + bw as u32 + 2) {
                let p = pixmap.pixel(px, py).expect("pixel");
                let (r, g, b) = (p.red() as i32, p.green() as i32, p.blue() as i32);
                if (r - 122).abs() < 40 && (g - 162).abs() < 40 && (b - 247).abs() < 40 {
                    let dx = px as f32 + 0.5 - cx;
                    let dy = py as f32 + 0.5 - cy;
                    let dist = dx.hypot(dy);
                    if (ring_r - 2.0..=ring_r + 2.0).contains(&dist) {
                        ring_px += 1;
                    }
                }
            }
        }
        assert!(
            ring_px > 25,
            "expected an accent ring around the hovered button, got {ring_px} px"
        );
    }

    #[test]
    fn default_config_layout_reproduces_the_spike_geometry() {
        let mut engine = TextEngine::new();
        let config = config();
        let theme = &config.theme;
        let (islands, hit) = layout_frame(400.0, &mut engine, &test_model(), &config);

        // Workspaces + clock + the F9 bell (no focused app): 30px pills.
        assert_eq!(islands.len(), 3);
        for island in &islands {
            assert_eq!(island.rect.y, 5.0);
            assert_eq!(island.rect.height, 30.0);
            assert_eq!(island.radius, 15.0);
        }
        // Two chips (26 + 4 gap) plus 10px padding on each side.
        assert_eq!(islands[0].rect.width, 2.0 * 26.0 + 4.0 + 20.0);
        assert_eq!(islands[1].rect.x, islands[0].rect.right() + 10.0);
        // The right island: bell chip + padding, then speaker chip, gap,
        // mic chip, padding (F10: the audio chips joined the bell's island).
        assert_eq!(
            islands[2].rect.width,
            16.0 + 28.0 + (16.0 + 6.0 + 16.0 + 28.0)
        );

        // Hit-test rects: pills are the islands; the bell is its icon chip
        // (the click target).
        assert_eq!(hit.ws_pill, rect_tuple(islands[0].rect));
        assert_eq!(hit.time_pill, rect_tuple(islands[1].rect));
        let IslandItem::Bell { rect } = &islands[2].items[0] else {
            panic!("expected the bell item");
        };
        assert_eq!(hit.bell, Some(rect_tuple(*rect)));
        // F10: the audio chips follow the bell, speaker then mic.
        assert_eq!(hit.audio.len(), 2);
        assert_eq!(hit.audio[0].1, Device::Output);
        assert_eq!(hit.audio[1].1, Device::Mic);
        assert!(hit.audio[0].0 .0 < hit.audio[1].0 .0, "speaker left of mic");
        assert_eq!(hit.app_pill, None);

        // Chip at (island + padding, vertically centered, 26x20).
        let IslandItem::Chip { rect, .. } = &islands[0].items[0] else {
            panic!("expected the first workspace chip");
        };
        assert_eq!(
            *rect,
            layout::Rect::new(islands[0].rect.x + theme.island.ws_padding, 10.0, 26.0, 20.0)
        );

        // Clock text starts after the text padding, on the line box.
        let IslandItem::Text { rect, .. } = &islands[1].items[0] else {
            panic!("expected the clock text");
        };
        assert_eq!(rect.x, islands[1].rect.x + theme.island.text_padding);
        assert_eq!(rect.y, 5.0 + (30.0 - theme.text.line_height) / 2.0);
    }

    #[test]
    fn media_island_draws_the_playing_track_and_hides_when_idle() {
        // F11 S2: a playing player gains the slotted island between the
        // focused-app and clock islands; with only a paused player the
        // frame is EXACTLY the idle baseline (island dropped, not sized 0).
        let config = config();
        let track = media::PlayerState {
            identity: "spotify".into(),
            status: media::PlaybackStatus::Playing,
            track: media::TrackMeta {
                title: "Fake Song".into(),
                artists: vec!["Fake Artist".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut playing = test_model();
        playing.media = vec![track.clone()];
        let mut engine = TextEngine::new();
        let (islands, _hit) = layout_frame(400.0, &mut engine, &playing, &config);
        let island = islands
            .iter()
            .find(|i| i.modules == vec!["media"])
            .expect("playing player shows the media island");
        let IslandItem::Media { text, .. } = &island.items[0] else {
            panic!("expected the media item");
        };
        // BLOCK (review): the 400px fixture strip cannot hold the full
        // track text next to the other islands — the island must be FITTED
        // to the actual leftover width (ellipsis-marked), never overflow.
        assert!(
            text == "Fake Song · Fake Artist" || text.ends_with('…'),
            "full text or a marked fit, got {text}"
        );
        assert!(
            island.rect.right() <= 400.0,
            "fitted island must respect the strip, right edge {}",
            island.rect.right()
        );
        // It sits before the clock island (default slot order); what
        // precedes it depends on the fixture (no focused app here).
        let media_index = islands.iter().position(|i| i.modules == vec!["media"]).unwrap();
        assert_eq!(islands[media_index + 1].modules.iter().any(|m| m == "clock"), true);
        assert_eq!(
            islands[..media_index].iter().any(|i| i.modules == vec!["media"]),
            false,
            "exactly one media island"
        );

        // Paused-only: byte-identical island set to the idle baseline.
        let mut paused = test_model();
        paused.media = vec![media::PlayerState { status: media::PlaybackStatus::Paused, ..track }];
        let (paused_islands, _) = layout_frame(400.0, &mut engine, &paused, &config);
        let (idle_islands, _) = layout_frame(400.0, &mut engine, &test_model(), &config);
        assert_eq!(paused_islands, idle_islands, "paused must not take space");
    }

    #[test]
    fn rgba_to_bgra_tolerates_pool_padding() {
        // SlotPool slots are 32-byte aligned: a menu canvas of 2131x48 px
        // (409136 bytes) lands in a 409152-byte slot. The conversion must
        // copy exactly the canvas and leave the padding untouched.
        let src = [10u8, 20, 30, 40, 50, 60, 70, 80];
        let mut dst = vec![0u8; src.len() + 16];
        rgba_to_bgra(&src, &mut dst);
        assert_eq!(&dst[..8], &[30, 20, 10, 40, 70, 60, 50, 80]);
        assert!(dst[8..].iter().all(|&b| b == 0), "padding must stay zero");
    }

    #[test]
    #[should_panic]
    fn rgba_to_bgra_rejects_short_destination() {
        let src = [0u8; 8];
        let mut dst = [0u8; 4];
        rgba_to_bgra(&src, &mut dst);
    }

    #[test]
    fn rgba_to_bgra_is_exact_when_sizes_match() {
        let src = [1u8, 2, 3, 4, 255, 254, 253, 252];
        let mut dst = vec![0u8; src.len()];
        rgba_to_bgra(&src, &mut dst);
        assert_eq!(dst, [3, 2, 1, 4, 253, 254, 255, 252]);
    }

    fn tray_config() -> BarConfig {
        let doc = Document::parse(
            "[module.tray]\ntype = \"tray\"\n\n[[slot]]\nmodules = [\"tray\"]\n",
        )
        .expect("document");
        BarConfig::new(doc).expect("config")
    }

    fn solid_icon(width: u32, height: u32, rgba: [u8; 4]) -> IconPixmap {
        IconPixmap::new(width, height, rgba.repeat((width * height) as usize)).expect("icon")
    }

    #[test]
    fn tray_icons_are_scaled_to_fit_their_slots() {
        let config = tray_config();
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.tray = vec![TrayChip {
            key: "update".into(),
            // 4x8 source in an 18x18 slot: scale 2.25, 9x18 drawn, centered.
            icon_pixmaps: vec![solid_icon(4, 8, [255, 0, 0, 255])],
            icon_name: String::new(),
        }];
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config, 1.0);

        let (rect, key) = layout.tray_icons.first().expect("tray hit rect");
        assert_eq!(key, "update");
        let center = pixmap
            .pixel((rect.0 + rect.2 / 2.0) as u32, (rect.1 + rect.3 / 2.0) as u32)
            .expect("pixel");
        assert_eq!([center.red(), center.green(), center.blue()], [255, 0, 0]);
        assert_eq!(center.alpha(), 255);

        // Aspect ratio preserved: the side margin is pill background.
        let margin = pixmap
            .pixel((rect.0 + 1.0) as u32, (rect.1 + rect.3 / 2.0) as u32)
            .expect("pixel");
        assert_eq!(
            [margin.red(), margin.green(), margin.blue()],
            [TOKYO_NIGHT.bg[0], TOKYO_NIGHT.bg[1], TOKYO_NIGHT.bg[2]]
        );
    }

    #[test]
    fn tray_items_without_an_icon_draw_nothing() {
        let config = tray_config();
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.tray = vec![TrayChip {
            key: "ghost".into(),
            icon_pixmaps: Vec::new(),
            icon_name: String::new(),
        }];
        let mut pixmap = Pixmap::new(400, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &config, 1.0);
        let (rect, _) = layout.tray_icons.first().expect("tray hit rect");
        let center = pixmap
            .pixel((rect.0 + rect.2 / 2.0) as u32, (rect.1 + rect.3 / 2.0) as u32)
            .expect("pixel");
        assert_eq!(
            [center.red(), center.green(), center.blue()],
            [TOKYO_NIGHT.bg[0], TOKYO_NIGHT.bg[1], TOKYO_NIGHT.bg[2]]
        );
    }

    fn menu_node(id: u32, label: &str, enabled: bool, children: Vec<MenuTree>) -> MenuTree {
        MenuTree {
            id,
            label: label.to_string(),
            enabled,
            submenu: !children.is_empty(),
            children,
        }
    }

    /// A cachy-update-style menu: header, a packages submenu with one disabled
    /// child, a separator, and an actionable entry.
    fn menu_fixture() -> MenuTree {
        menu_node(
            0,
            "",
            true,
            vec![
                menu_node(9, "9 actualizaciones disponibles", true, vec![]),
                menu_node(
                    10,
                    "Paquetes (9)",
                    true,
                    vec![
                        menu_node(11, "rust 1:1.100.1-2 -> 1:1.101.0-1", true, vec![]),
                        menu_node(13, "lazygit 0.68.0-1.1 -> 0.69.0-1.1", false, vec![]),
                    ],
                ),
                menu_node(20, "", true, vec![]),
                menu_node(24, "Ejecutar Cachy-Update", true, vec![]),
            ],
        )
    }

    #[test]
    fn menu_rows_are_hit_tested_per_entry() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let layout = layout_menu(
            &mut engine,
            &menu_fixture(),
            (100.0, 40.0),
            (1440.0, 900.0),
            &theme,
        );

        // One row per renderable entry: the separator is skipped and the
        // submenu children follow their parent.
        assert_eq!(
            layout.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![9, 10, 11, 13, 24]
        );
        assert_eq!(layout.size.1, MENU_PADDING * 2.0 + 5.0 * MENU_ROW_HEIGHT);
        assert_eq!(layout.origin, (100.0, 40.0));

        // Every row hit-tests at its center, and only there.
        for row in &layout.rows {
            let (x, y, w, h) = row.rect;
            assert_eq!(
                layout.row_at(x + w / 2.0, y + h / 2.0).map(|hit| hit.id),
                Some(row.id)
            );
        }
        assert_eq!(layout.row_at(1.0, 1.0), None, "padding is not a row");
        let last = layout.rows.last().expect("rows");
        assert_eq!(
            layout.row_at(50.0, last.rect.1 + last.rect.3 + 1.0),
            None,
            "below the last row"
        );

        // enabled/disabled/submenu state survives the flatten.
        assert!(layout.row(9).expect("header").enabled);
        assert!(!layout.row(9).expect("header").submenu);
        assert!(layout.row(10).expect("packages").submenu);
        assert!(!layout.row(13).expect("nested update").enabled);
        assert!(layout.row(24).expect("action").enabled);

        // Submenu children are indented one level below their parent.
        assert_eq!(layout.row(10).expect("parent").depth, 0);
        assert_eq!(layout.row(11).expect("child").depth, 1);
        assert!(
            layout.row(11).expect("child").text_x > layout.row(10).expect("parent").text_x,
            "nested entries must indent"
        );
    }

    #[test]
    fn menu_is_clamped_inside_the_output() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let bounds = (1440.0, 900.0);

        // Bottom-right click: the menu flips back inside the output.
        let layout = layout_menu(&mut engine, &menu_fixture(), (1439.0, 899.0), bounds, &theme);
        assert!(layout.origin.0 + layout.size.0 <= bounds.0, "{:?}", layout.origin);
        assert!(layout.origin.1 + layout.size.1 <= bounds.1, "{:?}", layout.origin);

        // A click with room around it stays exactly at the click point.
        let layout = layout_menu(&mut engine, &menu_fixture(), (10.0, 20.0), bounds, &theme);
        assert_eq!(layout.origin, (10.0, 20.0));

        // Narrow output: the menu shrinks to fit instead of overflowing.
        let layout = layout_menu(&mut engine, &menu_fixture(), (0.0, 0.0), (80.0, 900.0), &theme);
        assert!(layout.size.0 <= 80.0, "width {}", layout.size.0);
    }

    #[test]
    fn menu_draws_panel_and_hover() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let layout = layout_menu(&mut engine, &menu_fixture(), (0.0, 0.0), (1440.0, 900.0), &theme);
        let mut pixmap =
            Pixmap::new(layout.size.0 as u32, layout.size.1 as u32).expect("pixmap");
        draw_menu(&mut pixmap, &mut engine, &layout, Some(9), &theme, 1.0);

        // Inside the rounded panel (clear of the corners): the background token.
        let panel = pixmap.pixel((layout.size.0 / 2.0) as u32, 2).expect("pixel");
        assert_eq!(
            [panel.red(), panel.green(), panel.blue()],
            [theme.bg.r, theme.bg.g, theme.bg.b]
        );

        // The hovered row is filled with the hover token clear of its text.
        let row = layout.row(9).expect("hovered row");
        let hover = pixmap
            .pixel(
                (row.rect.0 + row.rect.2 - 2.0) as u32,
                (row.rect.1 + row.rect.3 / 2.0) as u32,
            )
            .expect("pixel");
        assert_eq!(
            [hover.red(), hover.green(), hover.blue()],
            [theme.hover.r, theme.hover.g, theme.hover.b]
        );
    }

    #[test]
    fn disabled_menu_entries_are_dimmed() {
        let fg = TOKYO_NIGHT.fg;
        let bg = TOKYO_NIGHT.bg;
        let dim = mix(fg, bg, 0.45);
        for channel in 0..3 {
            assert!(dim[channel] < fg[channel], "dimmer than the foreground");
            assert!(dim[channel] > bg[channel], "lighter than the background");
        }
        assert_eq!(mix(fg, bg, 0.0), fg);
        assert_eq!(mix(fg, bg, 1.0), bg);
    }

    fn notification(body: &str, icon: &str) -> Notification {
        Notification {
            id: 7,
            app_name: "Test App".into(),
            app_icon: icon.into(),
            summary: "Build finished".into(),
            body: body.into(),
            urgency: Urgency::Normal,
            image: None,
            timeout: Some(std::time::Duration::from_secs(5)),
        }
    }

    #[test]
    fn banner_wraps_a_long_body_at_the_text_width() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let long = "a fairly long notification body that should wrap ".repeat(8);
        let mut no_icon = notification(&long, "");
        no_icon.app_name.clear();
        let layout = banner_layout(&mut engine, &no_icon, &theme);

        assert_eq!(layout.width, BANNER_WIDTH as u32);
        assert!(layout.body.len() > 1, "body should wrap: {:?}", layout.body);
        assert!(layout.height > theme.text.line_height as u32);
        assert_eq!(layout.icon, None);
        // Every wrapped line fits the 280px text column.
        let spec = TextSpec::from_theme(&theme);
        for line in &layout.body {
            assert!(
                engine.measure(line, spec, 1.0) <= BANNER_TEXT_WIDTH + 0.5,
                "line too wide: {line:?}"
            );
        }
    }

    #[test]
    fn banner_reserves_icon_space_and_grows_with_content() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let short = banner_layout(&mut engine, &notification("", "dialog-information"), &theme);
        let long = banner_layout(
            &mut engine,
            &notification(&"word ".repeat(80), "dialog-information"),
            &theme,
        );
        assert!(short.icon.is_some());
        assert!(short.summary_origin.0 > BANNER_PADDING);
        assert!(long.height > short.height);
    }

    #[test]
    fn banner_draws_background_and_text() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let notification = notification(&"body text that is drawn".repeat(4), "");
        let layout = banner_layout(&mut engine, &notification, &theme);
        let mut pixmap = Pixmap::new(layout.width, layout.height).expect("pixmap");
        draw_banner(&mut pixmap, &mut engine, &notification, &theme, 1.0);

        // Inside the rounded panel: the Tokyo Night background.
        let bg = pixmap.pixel(5, layout.height / 2).expect("pixel");
        assert_eq!(
            [bg.red(), bg.green(), bg.blue()],
            [theme.bg.r, theme.bg.g, theme.bg.b]
        );
        // Some non-background pixels exist where the text was drawn.
        let mut ink = 0;
        for y in 0..layout.height {
            for x in 0..layout.width {
                let p = pixmap.pixel(x, y).expect("pixel");
                if p.alpha() > 0
                    && [p.red(), p.green(), p.blue()] != [theme.bg.r, theme.bg.g, theme.bg.b]
                    && [p.red(), p.green(), p.blue()] != [theme.hover.r, theme.hover.g, theme.hover.b]
                {
                    ink += 1;
                }
            }
        }
        assert!(ink > 20, "expected banner text pixels, got {ink}");
    }

    #[test]
    fn custom_accent_token_reaches_the_drawn_chip() {
        let doc = Document::parse(
            "[tokens]\naccent = \"#ff0000\"\n\n[module.ws]\ntype = \"workspaces\"\n\n[[slot]]\nmodules = [\"ws\"]\n",
        )
        .expect("document");
        let config = BarConfig::new(doc).expect("config");
        let mut engine = TextEngine::new();
        let mut pixmap = Pixmap::new(200, 40).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &test_model(), &config, 1.0);

        let chip_x = layout.ws_pill.0 + config.theme.island.ws_padding;
        let chip_y =
            layout.ws_pill.1 + (config.theme.island.height - config.theme.chip.height) / 2.0;
        let px = pixmap
            .pixel((chip_x + 6.0) as u32, (chip_y + 6.0) as u32)
            .expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], [255, 0, 0]);
    }

    // -- settings panel (F4 T3) -------------------------------------------

    #[test]
    fn settings_layout_grows_one_row_per_output() {
        let outputs = vec![
            ("DP-2".to_string(), true),
            ("HDMI-A-2".to_string(), false),
        ];
        let layout = layout_settings_panel((1440.0, 900.0), &outputs);
        assert_eq!(layout.output_rows.len(), 2);
        // The "Monitores" section adds header + one row per output.
        assert_eq!(layout.size.1, settings_panel_height(2));
        // Rows sit below the fixed v1 content, inside the grown panel
        // (rects are bar-canvas; size is panel-local).
        let last = layout.output_rows.last().unwrap();
        assert!(last.rect.1 + last.rect.3 <= layout.origin.1 + layout.size.1);
        // Hit-testing resolves the output name under the pointer.
        let row = &layout.output_rows[0];
        assert_eq!(
            layout.output_toggle_at(row.rect.0 + 5.0, row.rect.1 + 5.0),
            Some("DP-2".to_string())
        );
        assert_eq!(layout.output_toggle_at(5.0, 5.0), None);
        // Surface height covers the panel plus the strip.
        assert!(settings_surface_height(2) >= layout.size.1 as u32 + 39);
    }

    fn panel_layout() -> SettingsLayout {
        layout_settings_panel((1440.0, 900.0), &[])
    }

    #[test]
    fn settings_panel_fits_and_clamps_inside_the_output() {
        let layout = panel_layout();
        // F17 T2: the panel grows by the "Estilo" selector row.
        assert_eq!(layout.size, (SETTINGS_PANEL_WIDTH, settings_panel_height(0)));
        assert_eq!(layout.origin, ((1440.0 - 360.0) / 2.0, BAR_HEIGHT as f32));

        // All three sections and every control fit inside the panel.
        let panel = layout.rect();
        assert_eq!(
            layout.headers.iter().map(|(_, title)| *title).collect::<Vec<_>>(),
            vec!["Tema", "Apariencia", "Comportamiento"]
        );
        let inside = |r: Rect| {
            r.0 >= panel.0
                && r.1 >= panel.1
                && r.0 + r.2 <= panel.0 + panel.2
                && r.1 + r.3 <= panel.1 + panel.3
        };
        for chip in &layout.swatches {
            assert!(inside(chip.rect), "swatch outside panel: {:?}", chip.rect);
        }
        assert!(inside(layout.close), "close button outside panel: {:?}", layout.close);
        assert!(layout.close_at(
            layout.close.0 + layout.close.2 / 2.0,
            layout.close.1 + layout.close.3 / 2.0
        ));
        assert!(!layout.close_at(-1.0, -1.0));
        for row in &layout.sliders {
            assert!(inside(row.rect), "slider outside panel: {:?}", row.rect);
            assert!(inside(row.track), "track outside panel: {:?}", row.track);
        }
        for row in &layout.toggles {
            assert!(inside(row.rect), "toggle outside panel: {:?}", row.rect);
        }
        let last = layout.toggles.last().expect("toggles").rect;
        assert!(
            last.1 + last.3 <= panel.1 + panel.3,
            "toggles overflow the panel"
        );

        // A narrow output clamps the panel width instead of overflowing it.
        let small = layout_settings_panel((300.0, 400.0), &[]);
        assert_eq!(small.size.0, 300.0 - PANEL_MARGIN * 2.0);
        assert_eq!(small.size.1, settings_panel_height(0));
        assert!(small.origin.0 >= 0.0 && small.origin.0 + small.size.0 <= 300.0);
        assert_eq!(small.origin.1, BAR_HEIGHT as f32);
    }

    #[test]
    fn settings_panel_sits_under_the_strip() {
        let layout = panel_layout();
        let panel = layout.rect();
        // The panel starts exactly at the strip's bottom edge and the whole
        // thing fits in the grown bar canvas (F17 T2: the canvas grows by
        // the Estilo row too).
        assert_eq!(panel.1, BAR_HEIGHT as f32);
        assert!(panel.1 + panel.3 <= settings_surface_height(0) as f32);
        // Every control lives below the strip too, never over the bar.
        for row in &layout.toggles {
            assert!(row.rect.1 >= BAR_HEIGHT as f32);
        }
        assert!(layout.close.1 >= BAR_HEIGHT as f32);
    }

    #[test]
    fn swatch_grid_hit_tests_each_preset() {
        let layout = panel_layout();
        assert_eq!(layout.swatches.len(), themes::PRESETS.len());
        for (index, chip) in layout.swatches.iter().enumerate() {
            assert_eq!(chip.preset, index);
            assert_eq!(
                layout.swatch_at(chip.rect.0 + chip.rect.2 / 2.0, chip.rect.1 + chip.rect.3 / 2.0),
                Some(index)
            );
        }
        assert_eq!(layout.swatch_at(-1.0, 0.0), None);
        assert_eq!(layout.swatch_at(1.0, layout.size.1 - 1.0), None);
        // Two columns: consecutive chips sit side by side, the third wraps.
        assert_eq!(layout.swatches[0].rect.1, layout.swatches[1].rect.1);
        assert!(layout.swatches[2].rect.1 > layout.swatches[0].rect.1);
    }

    #[test]
    fn settings_panel_draws_a_hover_ring_on_the_hovered_swatch() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let layout = panel_layout();
        let model = SettingsModel {
            state: SettingsState::default(),
            selected_theme: Some(0),
            hover_swatch: Some(1),
            output_bars: Vec::new(),
        };
        let mut pixmap = Pixmap::new(1440, settings_surface_height(0)).expect("pixmap");
        draw_settings_panel(&mut pixmap, &mut engine, &layout, &model, &theme, 1.0);

        // The hovered (unselected) chip carries a 1px fg outline on its top
        // edge; the unhovered unselected chip does not.
        let hovered = layout.swatches[1].rect;
        let px = pixmap
            .pixel((hovered.0 + hovered.2 / 2.0) as u32, hovered.1 as u32)
            .expect("pixel");
        assert_eq!(
            [px.red(), px.green(), px.blue()],
            [theme.fg.r, theme.fg.g, theme.fg.b],
            "hovered swatch shows a fg ring"
        );
        let plain = layout.swatches[3].rect;
        let px = pixmap
            .pixel((plain.0 + plain.2 / 2.0) as u32, plain.1 as u32)
            .expect("pixel");
        let own = preset_color(themes::PRESETS[3].bg);
        assert_eq!(
            [px.red(), px.green(), px.blue()],
            [own[0], own[1], own[2]],
            "unhovered unselected swatch keeps its own surface"
        );
    }

    #[test]
    fn switch_knobs_over_an_accent_track_use_on_accent() {
        // Ink accent: an fg knob (ink-on-ink #251b1a over #8a4136) would
        // vanish; the knob over an accent track draws in on_accent.
        let mut theme = config().theme;
        theme.accent = Rgba::rgb(0x8a, 0x41, 0x36);
        theme.fg = Rgba::rgb(0x25, 0x1b, 0x1a);
        theme.on_accent = Rgba::rgb(0xff, 0xf8, 0xf6);
        let mut engine = TextEngine::new();
        let layout = panel_layout();
        let model = SettingsModel {
            state: SettingsState::default(),
            selected_theme: None,
            hover_swatch: None,
            output_bars: Vec::new(),
        };
        let mut pixmap = Pixmap::new(1440, settings_surface_height(0)).expect("pixmap");
        draw_settings_panel(&mut pixmap, &mut engine, &layout, &model, &theme, 1.0);

        // "Menú del tray" defaults on (toggles[2]: the F17 Estilo row
        // leads the section, notifications follows): accent track, knob
        // right.
        let (sx, sy, sw, sh) = layout.toggles[2].switch;
        let px = pixmap
            .pixel((sx + sw - sh / 2.0) as u32, (sy + sh / 2.0) as u32)
            .expect("pixel");
        assert_eq!(
            [px.red(), px.green(), px.blue()],
            [0xff, 0xf8, 0xf6],
            "on-accent knob uses on_accent, never fg"
        );
        // The off knob (the Estilo row, off in the default config: over
        // the hover track) stays fg.
        let (sx, sy, sw, sh) = layout.toggles[0].switch;
        let px = pixmap
            .pixel((sx + sh / 2.0) as u32, (sy + sh / 2.0) as u32)
            .expect("pixel");
        assert_eq!(
            [px.red(), px.green(), px.blue()],
            [theme.fg.r, theme.fg.g, theme.fg.b],
            "off knob over the hover track keeps fg"
        );
    }

    #[test]
    fn swatch_grid_fits_six_presets_in_three_rows() {
        let layout = panel_layout();
        assert_eq!(layout.swatches.len(), 6, "the gallery carries six presets");
        let ys: Vec<f32> = layout.swatches.iter().map(|chip| chip.rect.1).collect();
        let mut distinct = ys.clone();
        distinct.sort_by(|a, b| a.partial_cmp(b).expect("finite y"));
        distinct.dedup();
        assert_eq!(distinct.len(), 3, "two columns wrap into three rows: {ys:?}");
        // Every chip stays inside the panel: no sixth-swatch overflow.
        for chip in &layout.swatches {
            let (x, y, w, h) = chip.rect;
            assert!(x >= layout.origin.0);
            assert!(x + w <= layout.origin.0 + layout.size.0);
            assert!(y >= layout.origin.1);
            assert!(y + h <= layout.origin.1 + layout.size.1, "chip overflows the panel");
        }
    }

    #[test]
    fn slider_mapping_hits_edges_and_clamps() {
        let layout = panel_layout();
        assert_eq!(layout.sliders.len(), SliderControl::ALL.len());
        for (index, row) in layout.sliders.iter().enumerate() {
            let (min, max) = row.control.range();
            let (tx, ty, tw, _th) = row.track;
            assert_eq!(layout.slider_value_at(index, tx), Some(min));
            assert_eq!(layout.slider_value_at(index, tx + tw), Some(max));
            assert_eq!(layout.slider_value_at(index, tx - 100.0), Some(min));
            assert_eq!(layout.slider_value_at(index, tx + tw + 100.0), Some(max));
            let mid = ((min + max) / 2.0).round();
            assert_eq!(layout.slider_value_at(index, tx + tw / 2.0), Some(mid));

            // Row-bound grab: the row's own area (label included)
            // starts its drag; the row ABOVE's band never does. Exact
            // edge ownership is asserted in the T2 layout test.
            assert_eq!(layout.slider_at(tx + tw / 2.0, ty + 2.0), Some(index));
            assert_eq!(layout.slider_at(tx + tw / 2.0, row.rect.1 + 1.0), Some(index));
        }
        assert_eq!(layout.slider_value_at(layout.sliders.len(), 10.0), None);
    }

    // -- F14 T2: shape, spacing and typography sliders ---------------------

    #[test]
    fn t2_slider_controls_carry_shape_spacing_and_typography() {
        assert_eq!(SliderControl::ALL.len(), 7, "four v1 sliders + the T2 trio");
        let trio = [
            (SliderControl::PillRadius, "pill_radius", "Redondeo de islas", 15.0),
            (SliderControl::ChipGap, "chip_gap", "Espacio entre chips", 4.0),
            (SliderControl::LineHeight, "line_height", "Altura de línea", 16.0),
        ];
        for (control, key, label, default) in trio {
            assert_eq!(control.table(), "tokens", "{key} lives in [tokens]");
            assert_eq!(control.key(), key);
            // Spanish labels, same convention as the v1 controls.
            assert_eq!(control.label(), label);
            let (min, max) = control.range();
            assert!(
                min <= default && default <= max,
                "{key} default {default} outside the slider range ({min}, {max})",
            );
            // value/set round trip through the read view.
            let mut state = SettingsState::default();
            assert_eq!(control.value(&state), default, "{key} default reads through");
            control.set(&mut state, min);
            assert_eq!(control.value(&state), min);
            control.set(&mut state, max + 99.0);
            assert_eq!(control.value(&state), max, "{key} clamps to the range");
        }
    }

    #[test]
    fn t2_panel_layouts_seven_sliders_without_overlap() {
        let layout = panel_layout();
        assert_eq!(layout.sliders.len(), 7);
        let panel = layout.rect();
        // Every slider (row, hit band, track) stays inside the panel: no
        // clipped rows from the grown content.
        let inside = |r: Rect| {
            r.0 >= panel.0
                && r.1 >= panel.1
                && r.0 + r.2 <= panel.0 + panel.2
                && r.1 + r.3 <= panel.1 + panel.3
        };
        for row in &layout.sliders {
            assert!(inside(row.rect), "row outside panel: {:?}", row.rect);
            assert!(inside(row.hit), "hit band outside panel: {:?}", row.hit);
            assert!(inside(row.track), "track outside panel: {:?}", row.track);
        }
        // Hit bands never overlap each other.
        for (i, a) in layout.sliders.iter().enumerate() {
            for b in &layout.sliders[i + 1..] {
                let disjoint = a.hit.1 + a.hit.3 <= b.hit.1 || b.hit.1 + b.hit.3 <= a.hit.1;
                assert!(disjoint, "overlapping hit bands: {:?} vs {:?}", a.hit, b.hit);
            }
        }
        // Row-bound hit geometry: each band is EXACTLY its own row, so a
        // click in a row's label area can never activate the preceding
        // slider's drag.
        for row in &layout.sliders {
            assert_eq!(row.hit, row.rect, "band must be row-bound: {:?}", row.control);
        }
        // Exact row boundaries: the top edge is inclusive, the bottom
        // edge is exclusive and owned by the NEXT row; rows are packed
        // with no gaps.
        for (index, row) in layout.sliders.iter().enumerate() {
            let cx = row.rect.0 + row.rect.2 / 2.0;
            assert_eq!(layout.slider_at(cx, row.rect.1), Some(index), "top edge");
            assert_eq!(
                layout.slider_at(cx, row.rect.1 + row.rect.3 - 0.5),
                Some(index),
                "own bottom pixel",
            );
            if index + 1 < layout.sliders.len() {
                let next = &layout.sliders[index + 1];
                assert_eq!(row.rect.1 + row.rect.3, next.rect.1, "rows packed without gaps");
                // Three pixels below the shared edge: only the NEXT row.
                assert_eq!(layout.slider_at(cx, next.rect.1 + 3.0), Some(index + 1));
            }
        }
        // Outside the packed section no slider starts: above row 0 (the
        // section header area) and below the last row.
        let first = layout.sliders.first().expect("sliders");
        assert_eq!(
            layout.slider_at(first.rect.0 + 1.0, first.rect.1 - 1.0),
            None,
            "above the section no drag starts",
        );
        let last = layout.sliders.last().expect("sliders");
        assert_eq!(
            layout.slider_at(last.rect.0 + 1.0, last.rect.1 + last.rect.3),
            None,
            "below the section no drag starts",
        );
        // Sliders never reach the toggles section.
        for slider in &layout.sliders {
            for toggle in &layout.toggles {
                let disjoint =
                    slider.hit.1 + slider.hit.3 <= toggle.rect.1 || toggle.rect.1 + toggle.rect.3 <= slider.hit.1;
                assert!(disjoint, "slider band {:?} overlaps toggle {:?}", slider.hit, toggle.rect);
            }
        }
        // The compact 7-row section fits the PREVIOUS height budget: the
        // v1 content stays at its pre-T2 552px; the F17 "Estilo" section
        // adds its own slice on top (settings_panel_height).
        assert_eq!(SETTINGS_PANEL_HEIGHT, 552.0);
        assert_eq!(layout.size.1, settings_panel_height(0));
        assert_eq!(settings_surface_height(0), BAR_HEIGHT + settings_panel_height(0) as u32);
    }

    // -- The "Estilo" style selector (F17 T2) ------------------------------

    #[test]
    fn the_desktop_style_toggle_round_trips_the_state() {
        let control = ToggleControl::DesktopStyle;
        assert_eq!(control.label(), "Estilo: Escritorio Caelestia");
        assert_eq!((control.table(), control.key()), ("desktop", "enabled"));
        let mut state = SettingsState::default();
        assert!(!control.value(&state));
        control.set(&mut state, true);
        assert!(control.value(&state));
        assert!(state.desktop_enabled);
    }

    #[test]
    fn the_estilo_selector_leads_the_comportamiento_section() {
        let layout = layout_settings_panel((1440.0, 900.0), &[]);
        // The style row is the section's first row and the panel's own
        // ALL ordering keeps the historical rows' indices (DesktopStyle
        // is LAST in ALL, FIRST on screen).
        assert_eq!(
            layout.toggles.first().map(|row| row.control),
            Some(ToggleControl::DesktopStyle)
        );
        assert_eq!(layout.toggles.len(), ToggleControl::ALL.len());
        let first = layout.toggles.first().expect("the style row");
        assert_eq!(
            layout.toggle_at(first.rect.0 + 5.0, first.rect.1 + 5.0),
            Some(0),
            "the lead row hit-tests to index 0"
        );
        // The panel still renders one row per control, under the
        // Comportamiento header.
        let header_y = layout
            .headers
            .iter()
            .find(|(_, title)| *title == "Comportamiento")
            .map(|((_, y), _)| *y)
            .expect("Comportamiento header");
        assert!(first.rect.1 > header_y);
    }

    #[test]
    fn the_standalone_layout_rehomes_the_panel_to_its_own_surface() {
        let bar = layout_settings_panel((1440.0, 900.0), &[]);
        let own = layout_standalone_settings_panel((1440.0, 900.0), &[]);
        assert_eq!(own.size, bar.size, "same panel, same size");
        assert_eq!(own.layout.origin, (0.0, 0.0));
        assert_eq!(own.layout.rect(), (0.0, 0.0, bar.size.0, bar.size.1));
        // Every rect is the bar-canvas rect shifted by the bar origin.
        let (ox, oy) = bar.origin;
        for (own_chip, bar_chip) in own.layout.swatches.iter().zip(&bar.swatches) {
            assert_eq!(
                own_chip.rect,
                (bar_chip.rect.0 - ox, bar_chip.rect.1 - oy, bar_chip.rect.2, bar_chip.rect.3)
            );
        }
        assert_eq!(own.layout.close, (bar.close.0 - ox, bar.close.1 - oy, bar.close.2, bar.close.3));
        assert!(own.layout.close_at(own.layout.close.0 + 2.0, own.layout.close.1 + 2.0));
        // The centered x feeds the layer surface's left margin.
        assert_eq!(own.x, ox);
        assert_eq!(own.layout.size.1, settings_panel_height(0));
        assert!(
            settings_panel_height(0) > SETTINGS_PANEL_HEIGHT,
            "the Estilo row adds height"
        );
    }

    #[test]
    fn t2_settings_labels_stay_clear_of_tracks_even_at_max_line() {
        // Dedicated compact panel metrics: the theme's line_height (user
        // scalable to 24 for banners) must not push slider label ink into
        // the 4px track groove at y+16. The value text shares the same
        // spec and top (digits have no descenders), so label clearance
        // proves value clearance.
        let mut engine = TextEngine::new();
        let tall = themed("line_height", "24");
        let layout = panel_layout();
        let model = SettingsModel {
            state: SettingsState::default(),
            selected_theme: Some(0),
            hover_swatch: None,
            output_bars: vec![],
        };
        let mut pixmap = Pixmap::new(1440, settings_surface_height(0)).expect("pixmap");
        draw_settings_panel(&mut pixmap, &mut engine, &layout, &model, &tall.theme, 1.0);
        let fg = rgba(tall.theme.fg);

        // Decoupling proof: theme line_height must not move PANEL label
        // ink at all. Render three panels with line_height 8/16/24 and
        // require pixel-identical label zones (left 60px of every slider
        // row; the track/thumb pixels there are theme-independent).
        let mut panels = Vec::new();
        for line in ["8", "16", "24"] {
            let theme = themed("line_height", line).theme;
            let mut pixmap = Pixmap::new(1440, settings_surface_height(0)).expect("pixmap");
            draw_settings_panel(&mut pixmap, &mut engine, &layout, &model, &theme, 1.0);
            panels.push(pixmap);
        }
        for row in &layout.sliders {
            let (rx, ry, _rw, _rh) = row.rect;
            for y in (ry as u32)..((ry + PANEL_SLIDER_HEIGHT) as u32) {
                for x in (rx as u32)..((rx + 60.0) as u32) {
                    let a = panels[0].pixel(x, y).expect("pixel");
                    for panel in &panels[1..] {
                        let b = panel.pixel(x, y).expect("pixel");
                        assert_eq!(
                            [a.red(), a.green(), a.blue(), a.alpha()],
                            [b.red(), b.green(), b.blue(), b.alpha()],
                            "panel label ink of {:?} moves with theme line_height at {},{}",
                            row.control,
                            x,
                            y,
                        );
                    }
                }
            }
        }

        for row in &layout.sliders {
            let (ty, _tw, _th) = (row.track.1, row.track.2, row.track.3);
            let rx = row.rect.0;
            // The groove band itself: no label ink may enter it (thumbs
            // sit at ≥ 82px for the default values, clear of the 60px
            // label zone).
            for y in (ty as u32)..((ty + PANEL_SLIDER_TRACK_H) as u32) {
                for x in (rx as u32)..((rx + 60.0) as u32) {
                    let px = pixmap.pixel(x, y).expect("pixel");
                    assert_ne!(
                        [px.red(), px.green(), px.blue()],
                        [fg[0], fg[1], fg[2]],
                        "label ink in the track groove of {:?} at {},{}",
                        row.control,
                        x,
                        y,
                    );
                }
            }
        }
    }

    /// F17 T12 fixture (offscreen only — never a screenshot): renders
    /// the settings panel with the «Gato bongo» row to a PNG under a
    /// temp dir. Run with:
    /// `OH_SHELL_T12_OUT=... cargo test -- --ignored render_t12_settings_panel --nocapture`
    #[test]
    #[ignore]
    fn render_t12_settings_panel() {
        let out = std::path::PathBuf::from(
            std::env::var("OH_SHELL_T12_OUT").unwrap_or_else(|_| std::env::temp_dir().display().to_string()),
        );
        std::fs::create_dir_all(&out).expect("fixture dir");
        let theme = crate::theme::default_theme().expect("theme");
        let mut model = SettingsModel {
            state: SettingsState::default(),
            selected_theme: Some(0),
            hover_swatch: None,
            output_bars: vec![("DP-2".into(), true), ("HDMI-A-1".into(), true)],
        };
        model.state.bongo_cat = true;
        model.state.desktop_enabled = true;
        let layout = layout_settings_panel((1280.0, 720.0), &model.output_bars);
        let w = 1280u32;
        let h = BAR_HEIGHT + settings_panel_height(model.output_bars.len()) as u32;
        let mut pixmap = Pixmap::new(w, h).expect("canvas");
        pixmap.fill(tiny_skia::Color::from_rgba8(26, 27, 38, 255));
        let mut engine = TextEngine::new();
        draw_settings_panel(&mut pixmap, &mut engine, &layout, &model, &theme, 1.0);
        let path = out.join("t12-settings-panel.png");
        pixmap.save_png(path.to_str().expect("path")).expect("panel PNG");
        println!("panel fixture under {}", out.display());
    }

    #[test]
    fn t2_panel_fits_a_720px_screen_with_outputs() {
        // Headless regression (verifier advisory): strip + panel + the
        // "Monitores" section must stay inside a 720px screen for 0, 1
        // and 2 outputs — checking the ACTUAL last hit bands, not the
        // height constants.
        for outputs in 0..=2usize {
            let bars: Vec<(String, bool)> =
                (0..outputs).map(|i| (format!("OUT-{i}"), true)).collect();
            let layout = layout_settings_panel((1280.0, 720.0), &bars);
            let panel_bottom = layout.origin.1 + layout.size.1;
            assert!(
                panel_bottom <= 720.0,
                "{outputs} outputs: panel bottom {panel_bottom} exceeds 720",
            );
            assert_eq!(panel_bottom, settings_surface_height(outputs) as f32);
            // The actual last interactive hit region of each section.
            let last_slider = layout.sliders.last().expect("sliders");
            assert!(
                last_slider.hit.1 + last_slider.hit.3 <= 720.0,
                "{outputs} outputs: last slider band {:?} exceeds 720",
                last_slider.hit,
            );
            for row in &layout.toggles {
                assert!(row.rect.1 + row.rect.3 <= 720.0, "{outputs} toggles exceed 720");
            }
            if let Some(row) = layout.output_rows.last() {
                assert!(
                    row.rect.1 + row.rect.3 <= 720.0,
                    "{outputs} outputs: last monitor toggle exceeds 720",
                );
            }
        }
    }

    /// The embedded default config with one `[tokens]` line overridden:
    /// a full document (slots and modules included) so islands actually
    /// lay out and draw.
    fn themed(token: &str, value: &str) -> BarConfig {
        let source = crate::theme::DEFAULT_CONFIG
            .lines()
            .map(|line| {
                if line.trim_start().starts_with(&format!("{token} =")) {
                    format!("{token} = {value}")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let document = crate::config::Document::parse(&source).expect("token config parses");
        BarConfig::new(document).expect("token config resolves")
    }

    #[test]
    fn t2_pill_radius_changes_drawn_corners() {
        let mut engine = TextEngine::new();
        let round = themed("pill_radius", "15");
        let square = themed("pill_radius", "0");
        let mut a = Pixmap::new(400, 40).expect("pixmap");
        let mut b = Pixmap::new(400, 40).expect("pixmap");
        let la = draw_bar(&mut a, &mut engine, &test_model(), &round, 1.0);
        draw_bar(&mut b, &mut engine, &test_model(), &square, 1.0);
        // The first island's top-left corner: fully rounded leaves it
        // transparent, radius 0 fills it.
        let corner = (la.ws_pill.0 as u32 + 1, la.ws_pill.1 as u32 + 1);
        let pa = a.pixel(corner.0, corner.1).expect("pixel");
        let pb = b.pixel(corner.0, corner.1).expect("pixel");
        assert_eq!(pa.alpha(), 0, "radius 15 leaves the corner transparent");
        assert!(pb.alpha() > 0, "radius 0 fills the corner");
    }

    #[test]
    fn t2_chip_gap_spreads_the_workspace_chips() {
        let mut engine = TextEngine::new();
        let tight = themed("chip_gap", "4");
        let wide = themed("chip_gap", "12");
        let mut a = Pixmap::new(400, 40).expect("pixmap");
        let mut b = Pixmap::new(400, 40).expect("pixmap");
        let la = draw_bar(&mut a, &mut engine, &test_model(), &tight, 1.0);
        let lb = draw_bar(&mut b, &mut engine, &test_model(), &wide, 1.0);
        // Two chips + one extra 8px of gap widen the island and shift the
        // second chip: real layout, not just a stored number.
        assert!(lb.ws_pill.2 > la.ws_pill.2, "wider gap widens the pill");
        let theme = &tight.theme;
        let chip1 = (la.ws_pill.0 + theme.island.ws_padding) as u32 + 2;
        let chip_y = (la.ws_pill.1 + (theme.island.height - theme.chip.height) / 2.0) as u32 + 6;
        let accent = rgba(tight.theme.accent);
        let focused = |pixmap: &Pixmap| {
            pixmap.pixel(chip1, chip_y).map(|p| [p.red(), p.green(), p.blue()]) == Some([accent[0], accent[1], accent[2]])
        };
        assert!(focused(&a), "chip 1 accent on the tight layout");
        // With a 12px gap the sampled point still belongs to chip 1 (the
        // chip itself never moves), proving the GAP moved chip 2 only.
        assert!(focused(&b), "chip 1 stays put when the gap grows");
    }

    #[test]
    fn t2_line_height_retypesets_wrapped_text() {
        let mut engine = TextEngine::new();
        let normal = themed("line_height", "16");
        let tall = themed("line_height", "24");
        assert_eq!(
            TextSpec::from_theme(&normal.theme).size,
            TextSpec::from_theme(&tall.theme).size,
            "font_size held constant",
        );
        // Multi-line text is where the line box is user-visible: the
        // notification banner's wrapped summary/body use line_height as
        // the line pitch (banner height grows with it).
        let note = notification("cron scheduled", "dialog-information");
        let mut a = Pixmap::new(400, 160).expect("pixmap");
        let mut b = Pixmap::new(400, 160).expect("pixmap");
        let la = draw_banner(&mut a, &mut engine, &note, &normal.theme, 1.0);
        let lb = draw_banner(&mut b, &mut engine, &note, &tall.theme, 1.0);
        assert!(lb.height > la.height, "taller line pitch grows the banner");
        let mut differing = 0;
        for y in 0..160 {
            for x in 0..400 {
                if a.pixel(x, y) != b.pixel(x, y) {
                    differing += 1;
                }
            }
        }
        assert!(differing > 0, "line_height must change the drawn text block");
    }

    #[test]
    fn toggle_flip_region_hit_tests_each_switch() {
        let layout = panel_layout();
        assert_eq!(layout.toggles.len(), ToggleControl::ALL.len());
        for (index, row) in layout.toggles.iter().enumerate() {
            let (sx, sy, sw, sh) = row.switch;
            // The switch itself flips, and so does the rest of its row.
            assert_eq!(layout.toggle_at(sx + sw / 2.0, sy + sh / 2.0), Some(index));
            assert_eq!(layout.toggle_at(row.rect.0 + 5.0, row.rect.1 + row.rect.3 / 2.0), Some(index));
            // The switch is drawn inside its row.
            assert!(rect_contains(row.rect, sx + 1.0, sy + 1.0));
        }
        let last = layout.toggles.last().expect("toggles");
        assert_eq!(layout.toggle_at(last.rect.0, last.rect.1 + last.rect.3 + 1.0), None);
        assert_eq!(layout.toggle_at(-1.0, 0.0), None);
    }

    #[test]
    fn settings_panel_draws_background_selection_and_switches() {
        let mut engine = TextEngine::new();
        let theme = config().theme;
        let layout = panel_layout();
        let model = SettingsModel {
            state: SettingsState::default(),
            selected_theme: Some(0),
            hover_swatch: None,
            output_bars: vec![("DP-2".into(), true), ("HDMI-A-2".into(), false)],
        };
        let mut pixmap =
            Pixmap::new(1440, settings_surface_height(2)).expect("pixmap");
        draw_settings_panel(&mut pixmap, &mut engine, &layout, &model, &theme, 1.0);

        // Inside the rounded panel, clear of the controls: the bg token.
        let bg = pixmap
            .pixel(
                layout.origin.0 as u32 + 4,
                layout.origin.1 as u32 + 240,
            )
            .expect("pixel");
        assert_eq!([bg.red(), bg.green(), bg.blue()], [theme.bg.r, theme.bg.g, theme.bg.b]);

        // The selected swatch has the accent outline on its top edge, the
        // unselected one does not.
        let selected = layout.swatches[0].rect;
        let px = pixmap
            .pixel((selected.0 + selected.2 / 2.0) as u32, selected.1 as u32 + 1)
            .expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], [theme.accent.r, theme.accent.g, theme.accent.b]);

        // Toggles: the Estilo row and notifications are off (hover track
        // on the right), tray menu is on (accent track on its left).
        let off = layout.toggles[0].switch;
        let px = pixmap.pixel((off.0 + off.2 - 4.0) as u32, (off.1 + off.3 / 2.0) as u32).expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], [theme.hover.r, theme.hover.g, theme.hover.b]);
        let on = layout.toggles[2].switch;
        let px = pixmap.pixel((on.0 + 4.0) as u32, (on.1 + on.3 / 2.0) as u32).expect("pixel");
        assert_eq!([px.red(), px.green(), px.blue()], [theme.accent.r, theme.accent.g, theme.accent.b]);
    }

    // --- F15 T10 S4: the font database limits CJK loading to the glyph
    // pages the theme's own text uses (the name seal's 音 U+97F3, drawn
    // with "Noto Serif CJK JP"), degrading to the remaining CJK faces as
    // fallback when the seal subset is unavailable.

    use cosmic_text::fontdb::{Database, FaceInfo, Language, Stretch, Style, Weight};

    /// One synthetic database face: real enough for the family policy,
    /// with no font bytes behind it.
    fn face_info(families: &[&str]) -> FaceInfo {
        FaceInfo {
            id: cosmic_text::fontdb::ID::dummy(),
            source: cosmic_text::fontdb::Source::File(std::path::PathBuf::from("/synthetic")),
            index: 0,
            families: families
                .iter()
                .map(|f| (f.to_string(), Language::English_UnitedStates))
                .collect(),
            post_script_name: families[0].to_string(),
            style: Style::Normal,
            weight: Weight::NORMAL,
            stretch: Stretch::Normal,
            monospaced: false,
        }
    }

    fn db_families(db: &Database) -> Vec<String> {
        let mut names: Vec<String> = db
            .faces()
            .flat_map(|f| f.families.iter().map(|(name, _)| name.clone()))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    #[test]
    fn cjk_curation_keeps_only_the_seal_subset_and_drops_other_cjk_faces() {
        let mut db = Database::new();
        db.push_face_info(face_info(&["Noto Sans"]));
        db.push_face_info(face_info(&["Noto Sans Mono"]));
        db.push_face_info(face_info(&["Noto Sans CJK SC"]));
        db.push_face_info(face_info(&["Noto Sans CJK JP"]));
        let seal_regular = db.push_face_info(face_info(&["Noto Serif CJK JP"]));
        let seal_light = db.push_face_info(face_info(&["Noto Serif CJK JP", "Noto Serif CJK JP Light"]));
        db.push_face_info(face_info(&["Noto Serif CJK TC"]));

        let report = limit_cjk_to_theme_pages(&mut db);

        assert_eq!(report.cjk_faces, 5, "every CJK face counts before curation");
        assert_eq!(report.seal_faces, 2, "both seal-family faces are the used subset");
        assert_eq!(report.kept_faces, 2, "only the seal subset stays loadable");

        let families = db_families(&db);
        assert!(
            families.iter().all(|f| !f.contains("Sans CJK")),
            "sans CJK bytes never load again: {families:?}"
        );
        assert!(
            families.iter().all(|f| !f.contains("Serif CJK TC")),
            "other serif variants dropped: {families:?}"
        );
        assert_eq!(
            families.iter().filter(|f| f.contains("Serif CJK")).count(),
            2,
            "the seal subset remains (JP + JP Light names, deduped): {families:?}"
        );
        // The theme's non-CJK faces are untouched.
        assert!(families.contains(&"Noto Sans".to_string()));
        assert!(families.contains(&"Noto Sans Mono".to_string()));
        // The kept seal faces stay addressable by id.
        assert_eq!(
            db.face(seal_regular).map(|f| f.families[0].0.clone()).as_deref(),
            Some("Noto Serif CJK JP")
        );
        assert_eq!(
            db.face(seal_light).map(|f| f.families[0].0.clone()).as_deref(),
            Some("Noto Serif CJK JP")
        );
    }

    #[test]
    fn cjk_curation_degrades_to_fallback_when_the_seal_subset_is_unavailable() {
        // No "Noto Serif CJK JP" on this system: curation keeps every CJK
        // face so the seal's glyph page stays renderable through the
        // fallback query instead of losing the page entirely.
        let mut db = Database::new();
        db.push_face_info(face_info(&["Noto Sans"]));
        db.push_face_info(face_info(&["Noto Sans CJK SC"]));
        db.push_face_info(face_info(&["Noto Serif CJK TC"]));

        let report = limit_cjk_to_theme_pages(&mut db);

        assert_eq!(report.cjk_faces, 2);
        assert_eq!(report.seal_faces, 0, "the preferred subset is absent");
        assert_eq!(report.kept_faces, 2, "degrade: keep the CJK faces as fallback");
        let families = db_families(&db);
        assert!(families.contains(&"Noto Sans CJK SC".to_string()));
        assert!(families.contains(&"Noto Serif CJK TC".to_string()));
    }

    #[test]
    fn engine_curates_its_database_and_the_seal_page_still_renders() {
        // The integration pin on the real system database. This desktop
        // ships the Noto CJK set (the same machines the pixel suite needs
        // Noto Sans on), so the seal subset must be found and everything
        // else dropped; the seal glyph must still render through the real
        // font bytes.
        let mut engine = TextEngine::new();
        let report = engine.cjk_curation();
        assert!(report.seal_faces > 0, "the system's Noto CJK set provides the seal subset: {report:?}");
        assert!(report.cjk_faces > report.seal_faces, "the system also ships non-seal CJK faces: {report:?}");
        assert_eq!(report.kept_faces, report.seal_faces, "only the seal subset stays loadable: {report:?}");

        let families = db_families(engine.db());
        assert!(
            families.iter().all(|f| !f.contains("Sans CJK")),
            "sans CJK bytes never load again: {families:?}"
        );

        // The theme's page still renders: the seal glyph shapes and lands
        // ink on the canvas.
        let mut pixmap = Pixmap::new(64, 64).expect("pixmap");
        let spec = TextSpec { family: SEAL_CJK_FAMILY, size: 40.0, line_height: 48.0 };
        engine.draw_text(&mut pixmap, "\u{97f3}", 4.0, 4.0, spec, 1.0, [10, 10, 10, 255]);
        let ink = pixmap.data().iter().filter(|&&a| a > 0).count();
        assert!(ink > 50, "the seal glyph page renders after curation (ink px {ink})");
    }
}

#[cfg(test)]
mod ring_debug {
    use super::tests::test_model;
    use super::*;

    #[test]
    fn dump_hover_button() {
        let mut engine = TextEngine::new();
        let mut model = test_model();
        model.popup_open = true;
        model.hover_button = Some(0);
        let mut pixmap = Pixmap::new(1440, BAR_HEIGHT_POPUP as u32).expect("pixmap");
        let layout = draw_bar(&mut pixmap, &mut engine, &model, &BarConfig::default(), 1.0);
        let popup = layout.popup.expect("popup");
        let (bx, by, bw, bh) = popup.buttons[0];
        println!("button rect: {bx},{by} {bw}x{bh}");
        let png = pixmap.encode_png().expect("encode");
        std::fs::write("/tmp/hover-button.png", png).expect("save");
    }
}
