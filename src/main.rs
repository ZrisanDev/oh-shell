//! oh-shell — F0 spike: quickshell-replica bar with damage-tracked software
//! rendering.
//!
//! Visual target: the user's running quickshell config — transparent top bar,
//! centered islands (workspaces | focused app | hora·fecha) in Tokyo Night.
//! Data is pushed the same way quickshell does it: a compositor event stream
//! (niri's JSON lines straight over `$NIRI_SOCKET`, F17 T20 — no `niri msg`
//! child, or the sway binary i3 protocol over `$SWAYSOCK` — selected by the
//! environment, F17 T1) triggers re-queries;
//! the clock refreshes on a 10s cadence. No polling loops, no app-name text
//! on the bar.

#[allow(dead_code)] // API consumed starting T2 (control center panel)
mod audio;
mod brightness;
#[allow(dead_code)] // consumed starting T4 (panel artwork on open)
mod artwork;
mod config;
mod desktop;
mod icons;
mod layout;
#[allow(dead_code)] // commands + panel API still consumed in T3/T4; the
                   // island consumes PlayerState/MediaEvent/handle since T2
mod media;
#[allow(dead_code)] // consumed by the control-center press arms + panel model
mod media_panel;
mod media_ui;
mod menu;
#[allow(dead_code)] // events consumed starting T2 (typed IPC wiring)
mod niri;
mod sway;
mod notifications;
mod osd;
mod render;

// F15 T8: the launcher page's app source and launch seam — the F12
// catalog (XDG desktop-entry discovery) and its `gio launch` hand-off,
// included verbatim like `osd/view.rs` includes the launcher's text
// engine. Both are std-only and carry their own pinned tests.
#[path = "bin/oh-launcher/catalog.rs"]
mod launcher_catalog;
#[path = "bin/oh-launcher/launch.rs"]
mod launcher_launch;

mod gif;
mod raster;
mod settings;
mod stats;
mod spectrum;
mod sysinfo;
mod theme;
mod perf;
mod trace;
mod themes;
mod weather;
mod tray;
/// F18 T1: battery (UPower) and power-profile (power-profiles-daemon)
/// state, signal-driven off the UI thread.
mod power;
mod wifi;
mod bluetooth;
mod watch;

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use calloop::channel::{channel, Event, Sender};
use calloop::timer::{TimeoutAction, Timer};
use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use chrono::{Datelike, Local};
use desktop::window::{frame_event_plan, resolved_screen, FrameEvent};
use serde::Deserialize;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputInfo, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler},
        pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, Proxy, QueueHandle,
};

/// Left mouse button (linux input-event-codes).
const BTN_LEFT: u32 = 0x110;
/// Right mouse button (linux input-event-codes).
const BTN_RIGHT: u32 = 0x111;

/// Two full-width slots so one frame can be in flight while the other draws.
const POOL_SLOTS: u32 = 2;
/// F9 S1: notification center history cap (oldest entries fall off).
const NOTIF_HISTORY_CAP: usize = 50;
/// Slots for the tray-menu popup pool (one frame in flight while drawing).
const MENU_POOL_SLOTS: u32 = 2;
/// Slots for the desktop settings panel's pool (F17 T2), same rule.
const SETTINGS_POOL_SLOTS: u32 = 2;
/// The desktop settings sheet's gap below the screen's top edge (F17 T2).
const SETTINGS_TOP_MARGIN: i32 = 12;
const MAX_POOL_WIDTH: u32 = 4096;
/// Buffer scale. On a scale-1 output, rendering at 2x and letting the
/// compositor downscale produces visible blur (bilinear resample); native 1x
/// + swash hinting is the sharp path. Keep 1 unless the output is HiDPI.
/// Override with OH_SHELL_SCALE (1-4).
const DEFAULT_SCALE: u32 = 1;

const DIAS_ABBR: [&str; 7] = ["dom", "lun", "mar", "mié", "jue", "vie", "sáb"];
const MESES_ABBR: [&str; 12] = [
    "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic",
];

/// The embedded default document plus its notification gate.
fn default_config_pair() -> (config::Document, theme::NotificationsConfig) {
    theme::parse_source(theme::DEFAULT_CONFIG).expect("embedded default config parses")
}

fn default_bar_config() -> render::BarConfig {
    let (document, notifications) = default_config_pair();
    let mut config =
        render::BarConfig::new(document).expect("the embedded default config resolves");
    config.theme.notifications = notifications;
    config
}

/// Parses, evaluates and validates one config source.
///
/// This is the whole candidate pipeline, shared by startup and live reload so
/// the two can never diverge: either the complete document resolves or the
/// caller keeps what it had (never a partial application).
fn eval_bar_config(source: &str) -> Result<render::BarConfig, String> {
    theme::evaluate_bar_config(source)
}

/// `OH_SHELL_CONFIG`, when set to a non-empty path.
fn config_path() -> Option<String> {
    std::env::var("OH_SHELL_CONFIG")
        .ok()
        .filter(|path| !path.is_empty())
}

/// The config the shell should LOAD at startup (L8 S3 #8):
/// `OH_SHELL_CONFIG` when set, else the user's saved
/// `~/.config/oh-shell/config.toml` when that file exists — the settings
/// panel's own fallback target, so a choice made there survives a
/// restart — else `None` (the embedded default). A broken saved file is
/// not filtered here: `load_bar_config` degrades it to the default with
/// one log line, never an exit.
fn startup_config_path(
    env_config: Option<&str>,
    home_config: Option<&std::path::Path>,
) -> Option<String> {
    if let Some(path) = env_config.filter(|path| !path.is_empty()) {
        return Some(path.to_string());
    }
    home_config
        .filter(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned())
}

/// Where the running config came from: a file that can be watched, or the
/// embedded default (S2: no file, no watcher).
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfigSource {
    File(String),
    Embedded,
}

fn config_source(path: Option<&str>) -> ConfigSource {
    match path {
        Some(path) if !path.is_empty() => ConfigSource::File(path.to_string()),
        _ => ConfigSource::Embedded,
    }
}

/// Resolves the bar config from `OH_SHELL_CONFIG` when set, else the
/// embedded default. Broken files (unreadable, invalid TOML, bad theme or
/// module parameters) warn on stderr and fall back instead of failing.
fn load_bar_config(path: Option<&str>) -> render::BarConfig {
    let Some(path) = path else {
        return default_bar_config();
    };
    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(err) => {
            eprintln!("oh-shell: cannot read {path}: {err}; using the built-in config");
            return default_bar_config();
        }
    };
    match eval_bar_config(&source) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("oh-shell: {err}; using the built-in config");
            default_bar_config()
        }
    }
}

/// Quiet window after the last config change before a reload runs. Editors
/// emit a burst of inotify events per save, so one save means one reload.
/// F17 T19 (S24): the arming quantum of the parked reload debounce — the
/// timer exists only while a change is pending.
const RELOAD_QUIET: Duration = Duration::from_millis(300);
/// Quiet window after the last slider move before the settings panel writes.
/// F17 T19 (S24): the arming quantum of the parked settings-save debounce.
const SETTINGS_SAVE_QUIET: Duration = Duration::from_millis(300);

/// What the reload timer should do on one tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadTick {
    /// No change is pending.
    Idle,
    /// A change is pending but the quiet window has not elapsed yet.
    Waiting(Duration),
    /// The window elapsed: run the reload now.
    Fire,
}

/// Quiet-window debounce for live config reloads.
///
/// Every change restarts the window, so a burst of writes (or an editor's
/// write-then-rename) collapses into a single reload. This is the gammastep
/// pending-flag pattern with a deadline instead of a bare flag: the timer
/// keeps the flag and the last change time, and only fires once the file has
/// been quiet for the whole window.
#[derive(Debug, Default)]
struct ReloadDebounce {
    last_change: Option<Instant>,
}

impl ReloadDebounce {
    /// Records a change, restarting the quiet window.
    fn changed(&mut self, now: Instant) {
        self.last_change = Some(now);
    }

    /// Whether a change is waiting for its quiet window (asserted by tests).
    #[cfg(test)]
    fn is_pending(&self) -> bool {
        self.last_change.is_some()
    }

    /// Consumes one timer tick: fire when the window elapsed, else report how
    /// long is left so the timer can re-arm exactly on the deadline.
    fn tick(&mut self, now: Instant, quiet: Duration) -> ReloadTick {
        let Some(last) = self.last_change else {
            return ReloadTick::Idle;
        };
        let elapsed = now.saturating_duration_since(last);
        if elapsed >= quiet {
            self.last_change = None;
            ReloadTick::Fire
        } else {
            ReloadTick::Waiting(quiet - elapsed)
        }
    }
}

/// The settings panel interaction state (F4 T3).
///
/// The panel renders INSIDE the bar surface (the proven popout mechanism),
/// so it owns no surface of its own. It edits the config FILE only; the
/// running bar changes through the existing live-reload path. `view` is what
/// the panel shows: the running config values with any local edit that has
/// not been applied yet merged on top, so a slider never snaps back to the
/// old value while the watcher is still parsing.
#[derive(Default)]
struct SettingsPanel {
    open: bool,
    /// Displayed values (running config + pending local edits).
    view: settings::SettingsState,
    /// Selected theme preset index, pending-aware.
    selected_theme: Option<usize>,
    /// Slider values edited locally but not yet seen in the running config.
    pending_sliders: [Option<f64>; render::SLIDER_COUNT],
    /// Toggle values edited locally but not yet seen in the running config.
    pending_toggles: [Option<bool>; render::TOGGLE_COUNT],
    /// Per-output bar toggles (output name, enabled), pending-aware (F6).
    output_bars: Vec<(String, bool)>,
    /// Theme preset clicked but not yet seen in the running config.
    pending_theme: Option<usize>,
    /// Preset the pointer hovers over (F14): panel hover feedback.
    hover_swatch: Option<usize>,
    /// Slider currently being dragged, if any.
    drag: Option<usize>,
    /// Quiet-window debounce for slider writes.
    save: ReloadDebounce,
    /// The desktop host's standalone layout (F17 T2): when Some, the
    /// panel rides its own layer surface over the framed desktop instead
    /// of the bar canvas, and every host decision (layout, close, redraw)
    /// routes to that surface.
    desktop_layout: Option<render::SettingsLayout>,
}

fn main() -> Result<()> {
    // F17 T19 (S24), measured and rejected: mallopt(M_ARENA_MAX, 2) was A/B
    // tested (idle and post-drawer PSS/RSS, 2×2 interleaved runs) and showed
    // no measurable effect on this workload — glibc's arena count never
    // becomes the constraint for one UI thread plus single-threaded workers
    // (idle 14.6 vs 14.7 MB, post-close 23.5 vs 23.4 MB, within run noise).
    // Dropped per the measure-first rule.
    let scale: u32 = std::env::var("OH_SHELL_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|s| (1..=4).contains(s))
        .unwrap_or(DEFAULT_SCALE);

    // One parse of the config at startup; the draw path consumes the same
    // document and theme for every frame. Without OH_SHELL_CONFIG the
    // saved home config loads when it exists (L8 S3 #8) — the same file
    // the settings panel writes.
    let config_path = {
        let env_config = std::env::var("OH_SHELL_CONFIG").ok();
        let home = std::env::var_os("HOME");
        let home_config = home.as_ref().map(|home| {
            std::path::Path::new(home).join(".config/oh-shell/config.toml")
        });
        startup_config_path(env_config.as_deref(), home_config.as_deref())
    };
    let bar_config = load_bar_config(config_path.as_deref());
    let bar_height = bar_config.theme.bar_height;
    let auto_hide = bar_config.theme.behavior.auto_hide;
    // DBusMenu work runs off the event loop, like the tray's activation.
    let (menu_tx, menu_rx) = channel::<menu::MenuEvent>();
    let menu_worker = spawn_menu_worker(menu_tx);

    let conn = Connection::connect_to_env().context("failed to connect to the Wayland display")?;
    let (globals, mut event_queue) = registry_queue_init(&conn).context("registry init failed")?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor unavailable")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("wlr-layer-shell unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm unavailable")?;

    // Bar surfaces are created after the output-discovery roundtrip below:
    // one per connected output (F5 S2).

    // F10: the audio event channel exists for the whole session and is
    // registered once; spawns and respawns (live reload) reuse it, so the
    // backend gate never needs event-loop access. Events carry the spawn
    // generation so a disabled or superseded backend's in-flight
    // snapshots can never be applied, whatever order the channel
    // delivers them in.
    let (audio_tx, audio_rx) = channel::<(u64, audio::AudioEvent)>();

    // F11 S2: the media event channel, registered once for the same
    // reason as the audio one — the backend gate never touches the loop.
    let (media_tx, media_rx) = channel::<(u64, media::MediaEvent)>();

    // F11 T4: the panel artwork loader's event channel, registered once
    // for the same reason; requests and cancels never need the loop.
    let (artwork_tx, artwork_rx) = channel::<(u64, artwork::ArtworkEvent)>();

    // F16 T5: the wallpaper worker — the `>wallpaper` picker's scan,
    // thumbnail and pick thread. Production binaries resolve off the
    // ambient PATH once; the worker never blocks the event loop.
    let (wallpaper_tx, wallpaper_rx) = channel::<desktop::wallpaper::WallpaperEvent>();
    let wallpaper_env = desktop::wallpaper::PickEnv::production();
    let wallpaper_worker = desktop::wallpaper::WallpaperWorker::new(
        move |event| wallpaper_tx.send(event).is_ok(),
        wallpaper_env,
    );
    // The shared theme-intent generation: a pick captures it, a manual theme
    // change or a newer pick bumps it, so a late matugen never wins.
    let wallpaper_intent = wallpaper_worker.intent_handle();

    let mut state = Shell {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        bars: Vec::new(),
        desktop_frames: Vec::new(),
        active_bar: 0,
        popup_bar: 0,
        auto_hide_enabled: auto_hide,
        scale,
        exit_requested: false,
        workspaces: Vec::new(),
        focused_app: String::new(),
        windows: std::collections::HashMap::new(),
        time_text: String::new(),
        date_text: String::new(),
        engine: render::TextEngine::new(),
        bar_config,
        bar_height,
        config_path: None,
        source_path: config_path.clone(),
        config_watched: false,
        settings: SettingsPanel::default(),
        reload: ReloadDebounce::default(),
        reload_timer: None,
        settings_save_timer: None,
        qh: qh.clone(),
        compositor: None,
        layer_shell: None,
        target_output: None,
        seat_state: SeatState::new(&globals, &qh),
        pointer: None,
        pointer_pos: (0.0, 0.0),
        popup_open: false,
        brightness: 100.0,
        slider_drag: false,
        pressed_button: None,
        hover_hora: false,
        hover_button: None,
        last_focus: None,
        focused_app_title: String::new(),
        resolver: icons::Resolver::from_env(),
        tray_items: Vec::new(),
        tray_activator: spawn_tray_activator(),
        menu_worker,
        menu_requested: false,
        test_panel_step: 0,
        test_popout_step: 0,
        test_drawer_step: 0,
        menu_origin: (0.0, 0.0),
        menu: None,
        menu_hover: None,
        menu_layer: None,
        menu_pool: None,
        menu_pool_size: 0,
        menu_configured: None,
        settings_layer: None,
        settings_pool: None,
        settings_pool_size: 0,
        settings_configured: None,
        settings_parked: false,
        stats_sampler: None,
        weather_cache: None,
        weather_fetched_at: None,
        weather_city_used: None,
        weather_inflight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        weather_feed: None,
        weather_last_failure: None,
        user_info: render::UserInfo::default(),
        latches: DashboardLatches::default(),
        avatar: None,
        avatar_feed: None,
        bongo_frames: None,
        bongo_frame: 0,
        bongo_pace: None,
        visualizer: None,
        visualizer_pace: None,
        visualizer_logged_absent: false,
        visualizer_logged_death: false,
        painted_spectrum: 0,
        settings_layer_output: None,
        settings_frame_index: None,
        banner_layer: None,
        banner_pool: None,
        banner_scratch: None,
        banner: None,
        banner_configure: BannerConfigure::default(),
        notification_commands: None,
        audio_events: audio_tx,
        audio_commands: None,
        audio_state: audio::AudioState::default(),
        audio_generation: 0,
        power_battery: None,
        power_profiles: None,
        power_commands: None,
        wifi: None,
        wifi_attempt: None,
        wifi_entry: None,
        wifi_commands: None,
        wifi_focus: None,
        wifi_held_key: None,
        bluetooth: None,
        bluetooth_attempt: None,
        bluetooth_commands: None,
        bluetooth_scan_open: false,
        audio_panel_open: false,
        audio_panel_bar: 0,
        // F18 T5 (S6): the classic bar's status panel (None = closed).
        status_panel_open: None,
        status_panel_bar: 0,
        audio_drag: AudioDrag::new(),
        // F16 S7: no panel drag in flight, no remembered desktop pointer.
        osd_drag: None,
        // F16 T3: no popout drag in flight, no tray-menu popout target.
        popout_drag: None,
        // F16 S15: no seek drag in flight.
        dash_seek_drag: None,
        // F16 S14: no slider gesture and no paced paint armed.
        slider_gesture: SliderGesture::new(),
        slider_edge: None,
        slider_pace: None,
        popout_menu_target: None,
        desktop_pointer: None,
        audio_status: None,
        audio_mic_stale: false,
        media_events: media_tx,
        media: MediaLifecycle::new(),
        artwork_events: artwork_tx,
        artwork: ArtworkPanel::new(),
        // F16 T5: the wallpaper worker behind the `>wallpaper` picker.
        wallpaper_worker,
        wallpaper_intent,
        audio_panel_card: None,
        media_status: None,
        notif_history: std::collections::VecDeque::new(),
        notif_unseen: 0,
        notif_dnd: false,
        notifs_toasts: Vec::new(),
        center_open: false,
        center_bar: 0,
        osd: osd::Osd::new(),
        osd_overlay: None,
        // F13 T1 S4: the live gamma rig — persistent per-output controls,
        // acquired lazily on the first user change.
        gamma: brightness::GammaRig::new(),
        gamma_pace: None,
        drawer_pace: None,
        drawer_clock: Instant::now(),
        loop_handle: None,
        launcher_focus: None,
        launcher_mods: desktop::launcher::LauncherMods::default(),
        launcher_held_key: None,
        keyboard: None,
        keyboard_pending: None,
        launcher_owner: None,
        launcher_surface: None,
    };

    // Discover outputs first: one bar per connected output (F5 S2).
    // OH_SHELL_OUTPUT pins the set to one named output (unset = all).
    event_queue.roundtrip(&mut state).context("initial roundtrip failed")?;
    let mut outputs: Vec<wl_output::WlOutput> = state
        .output_state
        .outputs()
        .filter(|o| {
            let name = state.output_state.info(o).and_then(|i| i.name);
            output_wanted(name.as_deref())
                && output_enabled_in_config(&state.bar_config.document.outputs, name.as_deref())
        })
        .collect();
    if outputs.is_empty() {
        // A named-but-missing OH_SHELL_OUTPUT falls back to one
        // compositor-chosen bar, like the spike did. A config that disables
        // every output deliberately starts with zero bars: the shell stays
        // alive and the watcher recreates bars when the config re-enables.
        if std::env::var("OH_SHELL_OUTPUT").is_ok() {
            outputs = state.output_state.outputs().take(1).collect();
        }
    }
    if state.desktop_enabled() {
        // F15 T4: the framed desktop replaces the horizontal bars — one
        // strip set per output, created through the same discovery rules.
        if outputs.is_empty() {
            eprintln!("desktop output: (compositor choice)");
            create_desktop_frame(
                &mut state.desktop_frames,
                &state.output_state,
                &state.shm,
                state.scale,
                &state.bar_config,
                &state.qh,
                &compositor,
                &layer_shell,
                None,
            )?;
        }
        for output in &outputs {
            let name = state.output_state.info(output).and_then(|i| i.name);
            eprintln!("desktop output: {}", name.unwrap_or_default());
            create_desktop_frame(
                &mut state.desktop_frames,
                &state.output_state,
                &state.shm,
                state.scale,
                &state.bar_config,
                &state.qh,
                &compositor,
                &layer_shell,
                Some(output),
            )?;
        }
    } else {
        if outputs.is_empty() {
            // No outputs reported at all: one unanchored bar; its output arrives
            // via surface_enter.
            eprintln!("bar output: (compositor choice)");
            create_bar(
                &mut state.bars,
                &state.shm,
                state.bar_height,
                state.scale,
                &state.output_state,
                &qh,
                &compositor,
                &layer_shell,
                None,
            )?;
        }
        for output in &outputs {
            let name = state.output_state.info(output).and_then(|i| i.name);
            eprintln!("bar output: {}", name.unwrap_or_default());
            create_bar(
                &mut state.bars,
                &state.shm,
                state.bar_height,
                state.scale,
                &state.output_state,
                &qh,
                &compositor,
                &layer_shell,
                Some(output),
            )?;
        }
    }

    // Notification banner: a second, simpler layer surface, created only when
    // the opt-in gate is on. It stays uncommitted until a notification arrives.
    if state.bar_config.theme.notifications.enabled {
        let banner_output = primary_surface_output(&state);
        let banner_surface = compositor.create_surface(&qh);
        let banner_layer = layer_shell.create_layer_surface(
            &qh,
            banner_surface,
            Layer::Top,
            Some("oh-shell-notification"),
            banner_output.as_ref(),
        );
        assert_banner_surface_state(&banner_layer);
        state.banner_layer = Some(banner_layer);

        let pool_size = render::BANNER_WIDTH as usize
            * render::BANNER_MAX_HEIGHT as usize
            * 4
            * 2
            * scale as usize;
        match SlotPool::new(pool_size, &state.shm) {
            Ok(pool) => state.banner_pool = Some(pool),
            Err(err) => eprintln!("oh-shell notifications: cannot create banner pool: {err}"),
        }
    }

    // F13 T3: the OSD's passive overlay — one pill, bottom center, painted
    // with the active theme. Created once, uncommitted: it stays unmapped
    // until the first indicator fires. Like the banner, it rides the first
    // surface's output (desktop frame in F15 desktop mode, else the bar).
    {
        let osd_output = primary_surface_output(&state);
        let osd_surface = compositor.create_surface(&qh);
        let osd_layer = layer_shell.create_layer_surface(
            &qh,
            osd_surface,
            Layer::Overlay,
            Some("oh-shell-osd"),
            osd_output.as_ref(),
        );
        state.osd_overlay = Some(osd::window::OsdOverlay::new(
            &compositor,
            osd_layer,
            &state.shm,
            osd_style(&state.bar_config.theme),
            scale,
        ));
    }
    // F13 S3: seed the OSD's brightness baseline with the shell's startup
    // value so the first real change (a slider drag) pops the indicator
    // instead of being eaten as the silent first observation.
    state.osd.observe_brightness(state.brightness, Instant::now());

    // Initial data load, like quickshell's triggeredOnStart handlers.
    // F17 verifier #1: under sway NOTHING compositor-bound runs on the
    // UI thread at startup — the event stream thread snapshots right
    // after subscribe and delivers through the feed below. Niri keeps
    // its synchronous startup snapshot, now bounded: the socket queries
    // run on a worker with an overall deadline (F17 T20), so a wedged
    // compositor costs startup at most the deadline, then one log line.
    if std::env::var("OH_SHELL_TEST_POPUP").is_ok() {
        state.popup_open = true;
    }
    if sway::socket_path().is_none() {
        snapshot_niri_state(&mut state);
    }
    update_clock(&mut state);

    // Kept for surfaces created after startup: the tray menu popup.
    state.target_output = primary_surface_output(&state);
    state.compositor = Some(compositor);
    state.layer_shell = Some(layer_shell);

    let mut event_loop: EventLoop<'static, Shell> =
        EventLoop::try_new().context("failed to create calloop event loop")?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("failed to register wayland source: {e}"))?;
    // Kept for surfaces/timers created after startup: the gamma pace timer.
    state.loop_handle = Some(event_loop.handle());
    // F16 T4 (S5): a keyboard capability delivered by the initial roundtrip
    // could not register its repeat source yet; register it now, once.
    state.register_pending_keyboard(&qh);
    // F17 T12: the user card's static rows — distro and compositor once
    // (the file and the sockets do not change mid-session); the uptime
    // line refreshes on the dashboard tick.
    state.seed_user_info();

    // Push feed: typed compositor events update state in place — no
    // subprocess re-query (niri child, or the sway i3-IPC thread; a
    // missing backend only logs, never aborts the shell — F17 T1).
    let (feed_tx, feed_rx) = channel::<FeedMsg>();
    spawn_event_stream(feed_tx.clone());

    // Push feed: SNI tray events from the blocking D-Bus client thread, sent
    // into the same calloop channel as niri's (one event-loop thread).
    let (tray_tx, tray_rx) = channel::<tray::TrayEvent>();
    std::thread::spawn(move || {
        if let Err(err) = tray::watch(tray_tx) {
            eprintln!("oh-shell tray: {err:#}");
        }
    });
    let tray_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(tray_rx, move |event, (), _state| {
            if let Event::Msg(tray_event) = event {
                let _ = tray_feed.send(FeedMsg::TrayEvent(tray_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register tray feed: {e}"))?;

    // Push feed: F18 power-state events from the blocking D-Bus watcher
    // on the SYSTEM bus (battery + power profiles), mirrored into the
    // shared feed like the tray's. Absent services are states, not
    // failures — the pill simply draws fewer icons.
    let (power_tx, power_rx) = channel::<power::PowerEvent>();
    std::thread::spawn(move || {
        if let Err(err) = power::watch(power_tx) {
            eprintln!("oh-shell power: {err:#}");
        }
    });
    let power_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(power_rx, move |event, (), _state| {
            if let Event::Msg(power_event) = event {
                let _ = power_feed.send(FeedMsg::PowerEvent(power_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register power feed: {e}"))?;

    // F18 T1 (S3): the profile-switch worker (its own thread, its own
    // lazily-opened system-bus connection; the UI only ever sends).
    let (power_command_tx, power_command_rx) = std::sync::mpsc::channel::<power::PowerCommand>();
    std::thread::spawn(move || power::serve_commands(power_command_rx));
    state.power_commands = Some(power_command_tx);

    // Push feed: F18 T2 (S4) Wi-Fi events from the NetworkManager
    // watcher on the SYSTEM bus (same push-feed shape as the power
    // watcher; absent NM / no adapter are states, not failures — the
    // pill simply draws no icon). Attempt feedback rides the same
    // channel from the write worker below.
    let (wifi_tx, wifi_rx) = channel::<wifi::WifiEvent>();
    std::thread::spawn(move || {
        if let Err(err) = wifi::watch(wifi_tx) {
            eprintln!("oh-shell wifi: {err:#}");
        }
    });
    let wifi_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(wifi_rx, move |event, (), _state| {
            if let Event::Msg(wifi_event) = event {
                let _ = wifi_feed.send(FeedMsg::WifiEvent(wifi_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register wifi feed: {e}"))?;

    // F18 T2 (S4): the Wi-Fi write worker (the power command pattern).
    // Its connect attempts report outcomes through its own feed
    // channel (mirrored into the shared feed like the watcher's), so
    // the panel's feedback line is NM's own truth, never an optimistic
    // write.
    let (wifi_command_tx, wifi_command_rx) = std::sync::mpsc::channel::<wifi::WifiCommand>();
    let (wifi_attempt_tx, wifi_attempt_rx) = channel::<wifi::WifiEvent>();
    let wifi_attempt_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(wifi_attempt_rx, move |event, (), _state| {
            if let Event::Msg(wifi_event) = event {
                let _ = wifi_attempt_feed.send(FeedMsg::WifiEvent(wifi_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register wifi attempt feed: {e}"))?;
    std::thread::spawn(move || {
        wifi::serve_commands(wifi_command_rx, wifi_attempt_tx);
    });
    state.wifi_commands = Some(wifi_command_tx);

    // F18 T3 (S5): the Bluetooth watcher (BlueZ, system bus) and the
    // write worker — the Wi-Fi wiring's exact shape. The scan lives in
    // the worker's commands: the wiring sends Start/StopScan on the
    // panel's open/close transitions only.
    let (bluetooth_tx, bluetooth_rx) = channel::<bluetooth::BtEvent>();
    std::thread::spawn(move || {
        if let Err(err) = bluetooth::watch(bluetooth_tx) {
            eprintln!("oh-shell bluetooth: {err:#}");
        }
    });
    let bluetooth_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(bluetooth_rx, move |event, (), _state| {
            if let Event::Msg(bluetooth_event) = event {
                let _ = bluetooth_feed.send(FeedMsg::BluetoothEvent(bluetooth_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register bluetooth feed: {e}"))?;
    let (bluetooth_command_tx, bluetooth_command_rx) =
        std::sync::mpsc::channel::<bluetooth::BtCommand>();
    let (bluetooth_attempt_tx, bluetooth_attempt_rx) = channel::<bluetooth::BtEvent>();
    let bluetooth_attempt_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(bluetooth_attempt_rx, move |event, (), _state| {
            if let Event::Msg(bluetooth_event) = event {
                let _ = bluetooth_attempt_feed.send(FeedMsg::BluetoothEvent(bluetooth_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register bluetooth attempt feed: {e}"))?;
    std::thread::spawn(move || {
        bluetooth::serve_commands(bluetooth_command_rx, bluetooth_attempt_tx);
    });
    state.bluetooth_commands = Some(bluetooth_command_tx);

    // Notification daemon: the D-Bus service only starts when the gate is on.
    if state.bar_config.theme.notifications.enabled {
        state.enable_notification_daemon();
    }

    // F10: audio backend events, mirrored into the shared feed like tray's.
    let audio_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(audio_rx, move |event, (), _state| {
            if let Event::Msg(audio_event) = event {
                let _ = audio_feed.send(FeedMsg::AudioEvent(audio_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register audio feed: {e}"))?;
    // F11 S2: media backend events, mirrored the same way.
    let media_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(media_rx, move |event, (), _state| {
            if let Event::Msg(media_event) = event {
                let _ = media_feed.send(FeedMsg::MediaEvent(media_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register media feed: {e}"))?;
    // F11 T4: the panel artwork loader's events, mirrored the same way.
    let artwork_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(artwork_rx, move |event, (), _state| {
            if let Event::Msg(artwork_event) = event {
                let _ = artwork_feed.send(FeedMsg::ArtworkEvent(artwork_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register artwork feed: {e}"))?;
    // F16 T5: the wallpaper worker's events, mirrored the same way.
    let wallpaper_feed = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(wallpaper_rx, move |event, (), _state| {
            if let Event::Msg(wallpaper_event) = event {
                let _ = wallpaper_feed.send(FeedMsg::WallpaperEvent(wallpaper_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register wallpaper feed: {e}"))?;
    // F17 T12: the weather + avatar workers, mirrored the same way —
    // short-lived threads whose answers the loop alone consumes.
    let (weather_tx, weather_rx) = channel::<weather::WeatherEvent>();
    state.weather_feed = Some(weather_tx);
    let weather_mirror = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(weather_rx, move |event, (), _state| {
            if let Event::Msg(weather_event) = event {
                let _ = weather_mirror.send(FeedMsg::WeatherEvent(weather_event));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register weather feed: {e}"))?;
    let (avatar_tx, avatar_rx) = channel::<Option<tiny_skia::Pixmap>>();
    state.avatar_feed = Some(avatar_tx);
    let avatar_mirror = feed_tx.clone();
    event_loop
        .handle()
        .insert_source(avatar_rx, move |event, (), _state| {
            if let Event::Msg(avatar) = event {
                let _ = avatar_mirror.send(FeedMsg::AvatarLoaded(avatar));
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register avatar feed: {e}"))?;

    // F16 T5: the startup pin is a worker task, not a second thread: the
    // restore and every user pick are one FIFO pipeline, so the newest
    // intent always wins (a restore can never overwrite a pick). No state
    // file, gone image, missing swaybg: nothing happens (the rotation
    // keeps going), and the theme needs no re-derivation.
    state
        .wallpaper_worker
        .request(desktop::wallpaper::WallpaperTask::Pin);
    // One audio backend, spawned only while a slot actually composes the
    // audio module (F10 S5); live reloads re-run this gate.
    state.sync_audio_backend();
    // One media backend, gated by the media module the same way (F11 S2).
    state.sync_media_backend();

    event_loop
        .handle()
        .insert_source(feed_rx, |event, (), state| match event {
            Event::Msg(FeedMsg::NiriEvent(event)) => apply_niri_event(state, event),
            Event::Msg(FeedMsg::TrayEvent(tray_event)) => state.handle_tray_event(tray_event),
            Event::Msg(FeedMsg::AudioEvent(audio_event)) => state.handle_audio_event(audio_event),
            Event::Msg(FeedMsg::PowerEvent(power_event)) => state.handle_power_event(power_event),
            Event::Msg(FeedMsg::WifiEvent(wifi_event)) => state.handle_wifi_event(wifi_event),
            Event::Msg(FeedMsg::BluetoothEvent(bluetooth_event)) => {
                state.handle_bluetooth_event(bluetooth_event)
            }
            Event::Msg(FeedMsg::MediaEvent(media_event)) => state.handle_media_event(media_event),
            Event::Msg(FeedMsg::ArtworkEvent(artwork_event)) => {
                state.handle_artwork_event(artwork_event)
            }
            Event::Msg(FeedMsg::WallpaperEvent(wallpaper_event)) => {
                state.handle_wallpaper_event(wallpaper_event)
            }
            Event::Msg(FeedMsg::WeatherEvent(weather_event)) => {
                state.handle_weather_event(weather_event)
            }
            Event::Msg(FeedMsg::AvatarLoaded(avatar)) => state.handle_avatar_loaded(avatar),
            Event::Msg(FeedMsg::EventStreamEnded) => { /* compositor gone; keep last frame */ }
            Event::Closed => {}
        })
        .map_err(|e| anyhow::anyhow!("failed to register niri feed: {e}"))?;

    // Clock cadence copied from the quickshell config: a 10s timer.
    event_loop
        .handle()
        .insert_source(Timer::from_duration(Duration::from_secs(10)), |_, (), state| {
            update_clock(state);
            TimeoutAction::ToDuration(Duration::from_secs(10))
        })
        .map_err(|e| anyhow::anyhow!("failed to register clock timer: {e}"))?;

    // F13 T3: a 500ms tick that only CHECKS the OSD's expiry — the pill is
    // hidden by the OSD's own window (osd::OSD_VISIBLE, 1.5s), exactly once,
    // at its deadline. One shared timer, no extra polling and no extra
    // wakeups. (F13 T1 S4 moved brightness itself to the live gamma rig;
    // there is no trailing spawn anymore.)
    event_loop
        .handle()
        .insert_source(Timer::from_duration(Duration::from_millis(500)), |_, (), state| {
            state.osd_tick();
            state.dash_seek_tick();
            TimeoutAction::ToDuration(Duration::from_millis(500))
        })
        .map_err(|e| anyhow::anyhow!("failed to register brightness timer: {e}"))?;

    // Settings panel slider writes: one gesture is one write burst, fired
    // 300ms after the last move (same quiet-window pattern as the reload).
    // F17 T19 (S24): the debounce timer is PARKED at startup — the idle
    // shell arms nothing; the first edit arms it at the quiet window
    // ([`Shell::arm_settings_save_timer`]), so an idle session costs zero
    // wakeups instead of a permanent 300ms poll.

    // OH_SHELL_TEST_PANEL: self-drive open/close/open to debug the panel
    // reopen path without manual input.
    if std::env::var("OH_SHELL_TEST_MENU").is_ok() {
        event_loop
            .handle()
            .insert_source(Timer::from_duration(Duration::from_secs(8)), |_, (), state| {
                // Debug: open the real tray menu through the same lazy path
                // the tray icon uses, to compare layer placement.
                let key = state
                    .tray_items
                    .iter()
                    .find(|item| item.menu.is_some())
                    .map(|item| item.key.clone());
                if let Some(key) = key {
                    eprintln!("oh-shell dbg: TEST menu open for {key}");
                    state.open_tray_menu(&key);
                }
                TimeoutAction::Drop
            })
            .map_err(|e| anyhow::anyhow!("failed to register test menu timer: {e}"))?;
    }
    if std::env::var("OH_SHELL_TEST_PANEL").is_ok() {
        event_loop
            .handle()
            .insert_source(Timer::from_duration(Duration::from_secs(2)), |_, (), state| {
                state.test_panel_step += 1;
                match state.test_panel_step {
                    1 | 3 | 5 => {
                        eprintln!("oh-shell dbg: TEST open step {}", state.test_panel_step);
                        state.open_settings_panel();
                        TimeoutAction::ToDuration(Duration::from_secs(2))
                    }
                    2 | 4 => {
                        eprintln!("oh-shell dbg: TEST close step {}", state.test_panel_step);
                        state.close_settings_panel();
                        TimeoutAction::ToDuration(Duration::from_secs(2))
                    }
                    _ => TimeoutAction::Drop,
                }
            })
            .map_err(|e| anyhow::anyhow!("failed to register test panel timer: {e}"))?;
    }
    // OH_SHELL_TEST_POPOUT: open/close/open/close the clock popout and
    // END CLOSED, so a memory probe sees the post-close pool (F8 S1).
    if std::env::var("OH_SHELL_TEST_POPOUT").is_ok() {
        event_loop
            .handle()
            .insert_source(Timer::from_duration(Duration::from_secs(2)), |_, (), state| {
                state.test_popout_step += 1;
                match state.test_popout_step {
                    1 | 3 => {
                        eprintln!("oh-shell dbg: TEST popout open step {}", state.test_popout_step);
                        state.set_popup_open(true);
                        TimeoutAction::ToDuration(Duration::from_secs(3))
                    }
                    2 | 4 => {
                        eprintln!("oh-shell dbg: TEST popout close step {}", state.test_popout_step);
                        state.set_popup_open(false);
                        TimeoutAction::ToDuration(Duration::from_secs(3))
                    }
                    _ => TimeoutAction::Drop,
                }
            })
            .map_err(|e| anyhow::anyhow!("failed to register test popout timer: {e}"))?;
    }
    // OH_SHELL_TEST_DRAWER (F17 T19): open/close the Dashboard drawer twice
    // through the REAL rail press path and END CLOSED, so a memory probe
    // sees the drawer surface, its pools and every dashboard asset after
    // the same close a user's dismissal takes. Each open dwell (8s) lets
    // the card fetch, the bongo decode and the drawer drive settle.
    if std::env::var("OH_SHELL_TEST_DRAWER").is_ok() {
        event_loop
            .handle()
            .insert_source(Timer::from_duration(Duration::from_secs(4)), |_, (), state| {
                state.test_drawer_step += 1;
                match state.test_drawer_step {
                    1 | 3 => {
                        eprintln!("oh-shell dbg: TEST drawer open step {}", state.test_drawer_step);
                        state.desktop_drawer_press(0, desktop::drawer::Drawer::Dashboard);
                        TimeoutAction::ToDuration(Duration::from_secs(8))
                    }
                    2 | 4 => {
                        eprintln!("oh-shell dbg: TEST drawer close step {}", state.test_drawer_step);
                        state.desktop_drawer_press(0, desktop::drawer::Drawer::Dashboard);
                        TimeoutAction::ToDuration(Duration::from_secs(8))
                    }
                    _ => {
                        eprintln!("oh-shell dbg: TEST drawer probe END CLOSED");
                        TimeoutAction::Drop
                    }
                }
            })
            .map_err(|e| anyhow::anyhow!("failed to register test drawer timer: {e}"))?;
    }

    // Live reload (F3 S2): only a file-backed config is watched. Raw inotify
    // events feed a quiet-window debounce; the timer then re-reads the file and
    // runs the same parse+eval pipeline as startup, swapping only on success.
    match config_source(config_path.as_deref()) {
        ConfigSource::File(path) => {
            let (watch_tx, watch_rx) = channel::<watch::WatchEvent>();
            match watch::spawn(path.clone(), watch_tx) {
                Ok(()) => {
                    state.config_path = Some(path);
                    state.config_watched = true;
                    event_loop
                        .handle()
                        .insert_source(watch_rx, |event, (), state: &mut Shell| match event {
                            Event::Msg(watch::WatchEvent::Changed) => state.config_changed(),
                            Event::Msg(watch::WatchEvent::Removed) => {
                                eprintln!(
                                    "oh-shell: config file removed; keeping the running config"
                                );
                                state.config_changed();
                            }
                            Event::Msg(watch::WatchEvent::Error(err)) => {
                                eprintln!(
                                    "oh-shell: config watch ended: {err}; live reload disabled"
                                );
                                // One last reload covers a change that arrived
                                // just before the watch ended.
                                state.reload_config();
                                state.config_path = None;
                                state.config_watched = false;
                            }
                            Event::Closed => {}
                        })
                        .map_err(|e| anyhow::anyhow!("failed to register config watch: {e}"))?;
                    // F17 T19 (S24): the reload debounce timer is PARKED — the
                    // idle shell arms nothing; [`Shell::config_changed`] arms
                    // it at the quiet window, so an untouched config costs
                    // zero wakeups instead of a permanent 300ms poll.
                }
                Err(err) => {
                    eprintln!("oh-shell: cannot watch {path}: {err}; live reload disabled");
                }
            }
        }
        ConfigSource::Embedded => {
            eprintln!("oh-shell: embedded config; live reload disabled");
        }
    }

    // Tray menu events: layout refreshes and activation requests.
    event_loop
        .handle()
        .insert_source(menu_rx, |event, (), state| {
            if let Event::Msg(menu_event) = event {
                state.handle_menu_event(menu_event);
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register menu feed: {e}"))?;

    loop {
        event_loop
            .dispatch(None, &mut state)
            .context("event loop dispatch failed")?;
        if state.exit_requested {
            break;
        }
    }

    Ok(())
}

/// Long-running compositor event stream (F17 T1): `SWAYSOCK` set means the
/// sway backend (binary i3 protocol, its own thread), otherwise the niri
/// socket stream (F17 T20: subscribe over `$NIRI_SOCKET`, no `niri msg`
/// child). Neither backend is allowed to kill the shell: an unset or
/// unreachable socket degrades to one log line and a bar without workspace
/// updates — never an exit.
fn spawn_event_stream(tx: Sender<FeedMsg>) {
    if let Some(path) = sway::socket_path() {
        std::thread::spawn(move || {
            sway::run_stream(&path, &mut |item| {
                let msg = match item {
                    sway::StreamOut::Event(event) => FeedMsg::NiriEvent(event),
                    sway::StreamOut::Ended => FeedMsg::EventStreamEnded,
                };
                let _ = tx.send(msg);
            });
        });
        return;
    }
    // F17 T20 (S25): niri rides its socket directly — same push loop the
    // `niri msg --json event-stream` child used to provide, with bounded
    // reconnects. An unset socket (one log here) or a dead one (one log
    // past the budget, inside `niri::run_stream`) leaves the bar running
    // with its last frame; nothing exits.
    let Some(path) = niri_socket_path() else {
        eprintln!(
            "oh-shell: no compositor IPC (SWAYSOCK/NIRI_SOCKET unset); the bar keeps running without workspace updates"
        );
        return;
    };
    std::thread::spawn(move || {
        niri::run_stream(&path, &mut |item| {
            let msg = match item {
                niri::StreamOut::Event(event) => FeedMsg::NiriEvent(event),
                niri::StreamOut::Ended => FeedMsg::EventStreamEnded,
            };
            let _ = tx.send(msg);
        });
    });
}

#[derive(Debug)]
enum FeedMsg {
    NiriEvent(niri::NiriEvent),
    EventStreamEnded,
    TrayEvent(tray::TrayEvent),
    /// F10: audio backend snapshots and stream-loss notices, tagged with
    /// the spawn generation (mirrors the tray feed: one event-loop
    /// thread, one shared feed channel).
    AudioEvent((u64, audio::AudioEvent)),
    /// F11 S2: media backend events, generation-tagged like the audio
    /// feed so a disabled or superseded backend's in-flight events are
    /// dropped unapplied, whatever order the shared channel delivered them.
    MediaEvent((u64, media::MediaEvent)),
    /// F18 T1 (S2/S3): power-state updates from the system-bus watcher
    /// (battery and power profiles), mirrored into the shared feed
    /// exactly like the tray's.
    PowerEvent(power::PowerEvent),
    /// F18 T2 (S4): Wi-Fi updates from the system-bus watcher and the
    /// write worker's attempt feedback, mirrored into the shared feed
    /// exactly like the power events.
    WifiEvent(wifi::WifiEvent),
    /// F18 T3 (S5): Bluetooth updates from the system-bus watcher and
    /// the write worker's attempt feedback, mirrored into the shared
    /// feed exactly like the Wi-Fi events.
    BluetoothEvent(bluetooth::BtEvent),
    /// F11 T4: the audio panel's artwork loader events, generation-tagged
    /// the same way; the loader exists only while the panel is open, so
    /// anything arriving after a close is dropped at the gate.
    ArtworkEvent((u64, artwork::ArtworkEvent)),
    /// F16 T5: the wallpaper worker's events — folder scans, decoded
    /// thumbnails, pick reports. One worker thread, one channel; the
    /// event loop only consumes.
    WallpaperEvent(desktop::wallpaper::WallpaperEvent),
    /// F17 T12: the weather worker's answer (loaded snapshot or honest
    /// failure). One short-lived thread per lookup; the loop only
    /// consumes.
    WeatherEvent(weather::WeatherEvent),
    /// F17 T12: the avatar worker's answer — the decoded `~/.face` or
    /// None (missing/undecodable). One short-lived thread per request.
    AvatarLoaded(Option<tiny_skia::Pixmap>),
}

/// F10: whether an audio event may apply. A snapshot carries the
/// generation of the backend that produced it; only the currently
/// running generation may apply. This is what makes disable → re-enable
/// across the one shared channel deterministic: a stopped backend's
/// in-flight snapshot can never resurrect, no matter whether the new
/// backend's first snapshot overtakes it in the channel.
fn audio_event_is_current(event_generation: u64, current_generation: u64) -> bool {
    event_generation == current_generation
}

/// F11: same gate for media events — one shared channel, many backend
/// generations; only the current generation's events may apply.
fn media_event_is_current(event_generation: u64, current_generation: u64) -> bool {
    event_generation == current_generation
}

/// F11: what the media sync gate does for one (module wanted, backend
/// running) state — pure so tests drive real live-reload transitions
/// against the production decision instead of a Shell mirror.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaSync {
    /// A slot composes the media module and no backend runs: spawn one.
    Spawn,
    /// No slot composes it anymore: stop the running backend.
    Stop,
    /// Nothing to do.
    None,
}

/// F11 T4 (L19 blocker 1): WHAT a frame does to the press-target
/// snapshot. The snapshot may only move when a HOST panel frame was
/// actually SUBMITTED — a model build for a bar that never drew (first
/// configure still pending, auto-hidden strip) must never decide what a
/// click means, and a NON-HOST draw must never TOUCH it (host A
/// submits, B redraws, A's press must stay live). Clearing belongs
/// exclusively to actual closure and explicit switches
/// (`close_audio_panel`, `reset_panel_state` for the removed-host death
/// and the popout takeover, `open_audio_panel`'s re-host) — a surviving
/// host keeps its submitted target even when a removal reindexes it.
fn bind_panel_card(
    frame_submitted: bool,
    panel_visible_on_host: bool,
    model_card: Option<media_panel::MediaCardModel>,
    current: &mut Option<media_panel::MediaCardModel>,
) -> bool {
    if !panel_visible_on_host || !frame_submitted {
        // A non-host draw or a model build that never drew: no-op.
        return false;
    }
    let changed = *current != model_card;
    *current = model_card;
    changed
}

/// F11 T4 (L19 blocker 2): what an APPLIED media event does to the
/// panel's status row. Media events manage ONLY the media line — each
/// failure line lives until ITS OWN recovery: the audio write-failure
/// line is not this function's parameter at all (media events never
/// touch it, not even to clear), and the audio backend's resync never
/// touches the media one. The renderer draws the media line over the
/// audio line while both exist.
fn status_row_after_media_event(
    failure: Option<(String, String)>,
    media_status: &mut Option<String>,
) -> bool {
    match failure {
        Some((identity, reason)) => {
            // L19 blocker 2: the media failure gets its OWN line (never
            // mistaken for an F10 audio write failure) and must NOT
            // delete the audio failure — the audio line survives the
            // media failure and every following media event until AUDIO
            // recovery (the audio backend's own resync). The renderer's
            // precedence draws the media line while both exist.
            *media_status = Some(format!("No se pudo enviar a {identity}: {reason}"));
            true
        }
        None => {
            // A media STATE event (Applied/Appeared/Updated/Removed/
            // Seeked/Lost) clears ONLY the media line — never the audio
            // write-failure line, which the audio backend's own resync
            // owns.
            media_status.take().is_some()
        }
    }
}

fn media_sync(wanted: bool, running: bool) -> MediaSync {
    match (wanted, running) {
        (true, false) => MediaSync::Spawn,
        (false, true) => MediaSync::Stop,
        (true, true) | (false, false) => MediaSync::None,
    }
}

/// The media backend handle seam. Production stores `media::MediaHandle`
/// (owning: drop/shutdown stops the backend); tests inject a recording
/// fake, so the PRODUCTION lifecycle logic runs without threads or a
/// session bus (BLOCK: no manually simulated reload effects).
trait MediaBackendHandle {
    /// The owning stop path ([`media::MediaHandle::shutdown`] in
    /// production).
    fn shutdown(self);
    /// One transport command, nonblocking (T4: the panel's media card).
    fn send(&self, command: media::MediaCommand);
}

impl MediaBackendHandle for media::MediaHandle {
    fn shutdown(self) {
        media::MediaHandle::shutdown(self);
    }

    fn send(&self, command: media::MediaCommand) {
        media::MediaHandle::send(self, command);
    }
}

/// F11: the media backend's lifecycle state — exactly the Shell's media
/// fields — with the spawn boundary injected. [`MediaLifecycle::sync`]
/// drives the real gate decision and both arms (generation bump, reset,
/// R4-002 degradation); [`MediaLifecycle::handle_event`] gates by
/// generation and runs the production reducer. Tests inject a fake handle
/// and call this logic directly instead of simulating it.
struct MediaLifecycle<B: MediaBackendHandle> {
    /// Generation of the running backend: bumped on every spawn and stop;
    /// events from any other generation are stragglers, dropped unapplied.
    generation: u64,
    /// Every tracked MPRIS player, paused ones retained for T4.
    players: Vec<media::PlayerState>,
    /// The running backend's owning handle; `None` while no slot composes
    /// the media module.
    backend: Option<B>,
}

impl<B: MediaBackendHandle> MediaLifecycle<B> {
    fn new() -> Self {
        Self { generation: 0, players: Vec::new(), backend: None }
    }

    /// The live-reload gate: spawn while a slot composes the media module
    /// (F10 S5's contract applied to media), stop when none does, no-op
    /// otherwise. `spawn` is the injected boundary: given the bumped
    /// generation it returns the backend handle (`None` = cannot spawn →
    /// degrade to an empty player list, never panic; the next reload
    /// retries once). Returns the decision taken.
    fn sync(&mut self, wanted: bool, spawn: impl FnOnce(u64) -> Option<B>) -> MediaSync {
        let decision = media_sync(wanted, self.backend.is_some());
        match decision {
            MediaSync::Spawn => {
                self.generation += 1;
                let generation = self.generation;
                match spawn(generation) {
                    Some(backend) => self.backend = Some(backend),
                    None => {
                        // Same degradation contract as audio (R4-002): no
                        // backend runs, the island stays hidden, and the
                        // next live reload retries the spawn once.
                        self.players = Vec::new();
                        eprintln!(
                            "oh-shell media: cannot spawn the feed thread; \
                             the media island stays hidden"
                        );
                    }
                }
            }
            MediaSync::Stop => {
                if let Some(backend) = self.backend.take() {
                    // Stragglers of this backend become stale immediately:
                    // its generation dies here, before any re-spawn. The
                    // tracked players reset — identity truth comes from
                    // the next backend's first Started snapshot (MPRIS
                    // always sends one on connect).
                    self.generation += 1;
                    self.players = Vec::new();
                    backend.shutdown();
                }
            }
            MediaSync::None => {}
        }
        decision
    }

    /// One generation-tagged backend event (the shared channel's shape):
    /// stragglers of other generations drop unapplied; current events run
    /// the production reducer.
    fn handle_event(&mut self, (generation, event): (u64, media::MediaEvent)) {
        if !media_event_is_current(generation, self.generation) {
            return;
        }
        apply_media_event(&mut self.players, event);
    }
}

impl<B: MediaBackendHandle> Drop for MediaLifecycle<B> {
    fn drop(&mut self) {
        // Ownership is the cleanup contract, like `MediaHandle`'s own
        // Drop: a lifecycle that goes away stops a still-running backend.
        if let Some(backend) = self.backend.take() {
            backend.shutdown();
        }
    }
}

/// F11 T4: the panel artwork handle seam. Production stores the T3
/// [`artwork::ArtworkLoader`] (owning: drop/cancel invalidates in-flight
/// work); tests inject a recording fake, so the PRODUCTION decision logic
/// runs without any transport, thread or network.
trait ArtworkHandle {
    /// Classifies and queues one source; `Err` = refused before any
    /// network (L11 policy). Returns the request generation.
    fn request(&self, art_url: &str) -> Result<u64, artwork::ArtworkError>;
    /// Invalidates everything in flight; results already queued die at
    /// the next delivery gate.
    fn cancel(&self);
    /// The generation every event must carry to be current.
    fn current_generation(&self) -> u64;
}

impl ArtworkHandle for artwork::ArtworkLoader {
    fn request(&self, art_url: &str) -> Result<u64, artwork::ArtworkError> {
        artwork::ArtworkLoader::request(self, art_url)
    }

    fn cancel(&self) {
        artwork::ArtworkLoader::cancel(self);
    }

    fn current_generation(&self) -> u64 {
        artwork::ArtworkLoader::current_generation(self)
    }
}

/// F11 T4: the audio panel's artwork state — exactly the Shell's panel
/// artwork fields — driven by the production decision logic:
/// [`media_panel::artwork_plan`] picks the arm, [`ArtworkHandle`] is the
/// injected boundary, [`artwork::artwork_event_is_current`] is the
/// delivery gate. The LOADER is the Shell session's: created lazily on
/// the first real request and then only ever CANCELLED (verification
/// blocker) — dropping and recreating it would restart its generation
/// clock at 1, and a stale `Loaded(1)`/`Failed(1)` of an earlier request
/// could pass the reopened panel's gate and repaint it. Close and every
/// other hide path cancel, so no fetch ever outlives the panel's source
/// (L14); a cancelled loader costs at most one parked worker thread for
/// the session, like the feed threads.
struct ArtworkPanel<B: ArtworkHandle> {
    /// The session's lazy loader: `None` only before the first real
    /// request (no worker exists yet, so no event can exist either).
    loader: Option<B>,
    /// The source an outstanding request or loaded image refers to.
    requested: Option<String>,
    /// The latest accepted artwork, shared with the renderer by `Arc`.
    art: Option<media_panel::SharedArt>,
}

impl<B: ArtworkHandle> ArtworkPanel<B> {
    fn new() -> Self {
        Self { loader: None, requested: None, art: None }
    }

    /// One sync for one displayed source (panel open, media event or
    /// open/close tail): runs [`media_panel::artwork_plan`]'s arm through
    /// the injected boundary. `spawn` lazily creates the handle on the
    /// first real request. Returns whether the image state changed (the
    /// caller redraws when it did).
    fn sync(&mut self, wanted: Option<&str>, spawn: impl FnOnce() -> B) -> bool {
        match media_panel::artwork_plan(wanted, self.requested.as_deref()) {
            media_panel::ArtworkPlan::Hold => false,
            media_panel::ArtworkPlan::Cancel => {
                // The displayed source disappeared or turned invalid:
                // nothing outstanding may survive it (L14). The loader
                // STAYS (verification): dropping it would restart its
                // generation clock for the next open.
                if let Some(loader) = &self.loader {
                    loader.cancel();
                }
                self.requested = None;
                self.art.take().is_some()
            }
            media_panel::ArtworkPlan::Request(url) => {
                // A distinct new source: the old image must not label the
                // new track even for the instant until the new load lands.
                self.art = None;
                let loader = self.loader.get_or_insert_with(spawn);
                match loader.request(&url) {
                    // In flight; a Failed event later keeps this recorded
                    // (one attempt per source, never a per-frame retry).
                    Ok(_) => {
                        self.requested = Some(url);
                        true
                    }
                    // Refused before any network (L11 classification):
                    // nothing outstanding, the placeholder draws. The
                    // loader stays — recreation would restart its clock.
                    Err(_) => {
                        loader.cancel();
                        self.requested = None;
                        true
                    }
                }
            }
        }
    }

    /// One loader event from the channel: only the open panel's CURRENT
    /// generation may apply (the artwork_event_is_current gate over the
    /// live loader; a closed panel drops everything). Returns whether the
    /// image state changed (the caller redraws when it did).
    fn handle_event(&mut self, (generation, event): (u64, artwork::ArtworkEvent)) -> bool {
        // A closed panel has no loader: nothing may apply. The generation
        // gate is the second lock (artwork_event_is_current) over the
        // live loader's own current generation.
        let Some(loader) = &self.loader else {
            return false;
        };
        if !artwork::artwork_event_is_current(generation, loader.current_generation()) {
            return false;
        }
        match event {
            artwork::ArtworkEvent::Loaded(pixmap) => {
                self.art = Some(std::sync::Arc::new(pixmap));
                true
            }
            // One attempt per source: the request stays recorded (no
            // retry storm); the placeholder draws until the source
            // changes or the panel reopens.
            artwork::ArtworkEvent::Failed(_) => {
                self.art = None;
                true
            }
        }
    }

    /// The panel closed: cancel everything in flight (L14) and drop the
    /// state. Returns whether the image state changed.
    fn close(&mut self) -> bool {
        if self.requested.is_none() && self.art.is_none() {
            return false;
        }
        // Cancel-on-close (L14): the generation bumps FIRST (via
        // cancel), so in-flight chains abort at the next hop boundary
        // and any racing result is undeliverable. The loader itself is
        // KEPT (verification blocker): recreation would restart its
        // generation clock and let an earlier request's queued result
        // pass the reopened panel's gate.
        if let Some(loader) = &self.loader {
            loader.cancel();
        }
        self.requested = None;
        self.art.take().is_some()
    }

    /// The artwork the renderer may draw (shared, never copied).
    fn art(&self) -> Option<media_panel::SharedArt> {
        self.art.clone()
    }
}

/// F17 T19 (S24): everything a CLOSED shell can show of the media state —
/// the media island's one line ([`media_ui::displayed_player`] +
/// [`media_ui::island_text`]), the exact pair both the classic bar's media
/// module and a rail media module render. `None` when nothing plays (the
/// island hides). A media event that changes nothing here — the browser's
/// 1 Hz progress tick, a paused player's metadata churn — must not cost a
/// full desktop repaint. Pure so tests pin the redraw gate.
type MediaIslandSummary = Option<(String, media::PlaybackStatus, String)>;

fn media_island_summary(players: &[media::PlayerState]) -> MediaIslandSummary {
    media_ui::displayed_player(players)
        .map(|player| (player.identity.clone(), player.status, media_ui::island_text(player)))
}

/// F17 T19 (S24): whether a media event moving `before` → `after` needs a
/// repaint while every media surface is closed: only when the island
/// summary moved. Pure so tests pin it.
fn closed_media_event_needs_redraw(before: MediaIslandSummary, after: MediaIslandSummary) -> bool {
    before != after
}

/// F11: applies one media event to the retained player list — the exact
/// decision layer `Shell::handle_media_event` runs (the draw tail stays in
/// the method). Pure over the list so tests exercise the production
/// reducer, not a mirror of it.
fn apply_media_event(players: &mut Vec<media::PlayerState>, event: media::MediaEvent) {
    match event {
        media::MediaEvent::Started(incoming) => {
            // Full snapshot (sorted by identity): the tracked list IS it.
            // Replaces everything, paused players included.
            *players = incoming;
        }
        media::MediaEvent::Appeared(player) | media::MediaEvent::Updated(player) => {
            // One player upserted by identity (the backend dedups signals;
            // this guards the UI side against a duplicate identity ever
            // re-appearing).
            match players.iter_mut().find(|tracked| tracked.identity == player.identity) {
                Some(tracked) => *tracked = player,
                None => players.push(player),
            }
        }
        media::MediaEvent::Removed(identity) => {
            players.retain(|tracked| tracked.identity != identity);
        }
        media::MediaEvent::Seeked { identity, position_micros } => {
            // No island use in S2 (no progress bar yet); keep the tracked
            // state truthful for the panel (T4).
            if let Some(tracked) =
                players.iter_mut().find(|tracked| tracked.identity == identity)
            {
                tracked.position_micros = Some(position_micros);
            }
        }
        media::MediaEvent::Lost(reason) => {
            // BLOCK (review): the bus died — every retained player is
            // stale. Clear the list: the island hides until the next
            // backend's `Started` snapshot re-proves playback.
            eprintln!("oh-shell media: connection lost ({reason}); island hidden until reconnect");
            players.clear();
        }
        media::MediaEvent::CommandFailed { identity, command, reason } => {
            // S2 has no controls: nothing to surface in the UI (T4 gives
            // CommandFailed its panel line, like the audio status). The
            // backend stays consistent; log for now.
            eprintln!("oh-shell media: {command:?} to {identity} failed: {reason}");
        }
    }
}

/// F10 R1-1: a lost event stream leaves the microphone's last mute state
/// unverified — a chip that keeps claiming "muted" after the stream died
/// is a false privacy assurance. The mark flips on `StreamLost`, clears
/// on the next fresh snapshot and ignores write failures. Returns
/// whether the mark changed (the caller redraws when it did).
fn mic_stale_transition(stale: &mut bool, event: &audio::AudioEvent) -> bool {
    let next = match event {
        audio::AudioEvent::State(_) => false,
        audio::AudioEvent::StreamLost(_) => true,
        // A write settlement says nothing about the mic's stream: keep.
        audio::AudioEvent::VolumeSettled { .. } => *stale,
        audio::AudioEvent::WriteFailed { .. } => *stale,
    };
    let changed = *stale != next;
    *stale = next;
    changed
}

/// F13 T3: the OSD's view of one audio device — exactly the fields the
/// state machine compares, straight from the real `DeviceState` (S2: any
/// source's change rides this snapshot path, no new shortcuts).
fn osd_snapshots(state: &audio::AudioState) -> (osd::DeviceSnapshot, osd::DeviceSnapshot) {
    // An unavailable device's leftover fields collapse canonically right
    // here, via the state machine's own constructor; `observe_device`
    // normalizes again regardless (defense in depth, pinned by its tests).
    let snap = |d: &audio::DeviceState| {
        if d.available {
            osd::DeviceSnapshot::available(d.volume, d.muted)
        } else {
            osd::DeviceSnapshot::default()
        }
    };
    (snap(&state.output), snap(&state.mic))
}

/// F13 T3: feeds one full snapshot to the OSD (output, then mic). Returns
/// whether any indicator (re)triggered — the caller shows `osd.active()`.
fn osd_observe_audio(osd: &mut osd::Osd, state: &audio::AudioState, now: Instant) -> bool {
    let (output, mic) = osd_snapshots(state);
    let out_changed = osd.observe_device(osd::OsdDevice::Output, output, now);
    let mic_changed = osd.observe_device(osd::OsdDevice::Mic, mic, now);
    out_changed || mic_changed
}

/// F13 T3: `StreamLost` means the mic now reads unknown (R1-1) — re-baseline
/// it silently so the revival snapshot never pops the OSD, even with a moved
/// level. Availability transitions are not level changes (T1's rule).
fn osd_observe_stream_lost(osd: &mut osd::Osd, now: Instant) {
    osd_observe_unavailable(osd, osd::OsdDevice::Mic, now);
}

/// F13 T3: records one device as unavailable (silent re-baseline). Shared
/// by `StreamLost` (mic) and the audio backend's stop arm (both devices).
fn osd_observe_unavailable(osd: &mut osd::Osd, device: osd::OsdDevice, now: Instant) {
    osd.observe_device(device, osd::DeviceSnapshot::default(), now);
}

/// F13 T3: the single dispatch seam from the OSD state machine to a show
/// sink. A producer observes a change; if the machine accepted it, the kind
/// it holds goes to `show` exactly once. Generic over the sink so the
/// pipeline test drives the REAL seam with a fake while the Shell passes
/// its actual overlay — the observe→dispatch chain itself is what's pinned.
fn osd_dispatch<S>(osd: &mut osd::Osd, changed: bool, show: &mut S)
where
    S: FnMut(osd::OsdKind),
{
    if changed {
        if let Some(kind) = osd.active() {
            show(kind);
        }
    }
}

/// T1 S2: which pointer outcomes touch an active brightness drag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragEndEvent {
    Release,
    Leave,
    Motion,
}

/// T1 S2: which pointer outcome finalizes an active brightness drag.
/// Release and Leave both do — a pointer that leaves the surface never
/// sees its release (the verifier blocker) — while motion steers the live
/// value and never finishes the drag.
fn drag_ends_brightness(kind: DragEndEvent) -> bool {
    matches!(kind, DragEndEvent::Release | DragEndEvent::Leave)
}

/// Consumes an active drag latch exactly once: `true` → the caller commits
/// the final value; `false` → the drag was already finished (no double
/// commit, and stale later motion cannot steer a consumed drag).
fn brightness_drag_end(slider_drag: &mut bool) -> bool {
    std::mem::take(slider_drag)
}

/// F13 S3/T1: the single write path for a shell brightness change — free so
/// the pipeline test drives the exact function the Shell method wraps:
/// stores the value and feeds the OSD (the dispatch decision rides
/// [`osd_dispatch`]). Returns whether the value actually moved (the caller
/// redraws when it did). The live gamma push is the Shell wrapper's job.
fn store_brightness<S>(
    brightness: &mut f32,
    osd: &mut osd::Osd,
    v: f32,
    now: Instant,
    show: &mut S,
) -> bool
where
    S: FnMut(osd::OsdKind),
{
    if v == *brightness {
        return false;
    }
    *brightness = v;
    let changed = osd.observe_brightness(v, now);
    // The dispatch is the point: without it the state machine flips while
    // the pill never appears (the verified blocker this seam pins).
    osd_dispatch(osd, changed, show);
    true
}

/// F13 S3: the OSD pill painted with the shell's ACTIVE theme — every
/// token it shows comes from the resolved `Theme` behind the bar. `dim`
/// is the theme's `muted` token (F14): pre-blended opaque secondary ink
/// (the launcher's `ViewStyle` convention), so the pill stays opaque per
/// theme.
fn osd_style(t: &theme::Theme) -> osd::view::OsdStyle {
    let rgba = |c: &theme::Rgba| [c.r, c.g, c.b, c.a];
    osd::view::OsdStyle {
        bg: rgba(&t.bg),
        fg: rgba(&t.fg),
        accent: rgba(&t.accent),
        hover: rgba(&t.hover),
        // F14: dim is the theme's muted ink. The Tokyo Night default IS
        // the historic 2/3 fg + 1/3 bg blend, so the pill is byte-identical
        // unless the theme (or preset) declares its own muted color.
        dim: rgba(&t.muted),
        family: t.text.family.clone(),
        // The label size stays the view's own default; only colors are themed.
        ..osd::view::OsdStyle::default()
    }
}

/// F10: the panel's transient status line for one failed volume/mute
/// write. The backend forces a resync snapshot after the failure, and
/// that snapshot clears the line — as brief as the failure itself.
fn audio_write_status(device: audio::Device, reason: &str) -> String {
    let target = match device {
        audio::Device::Output => "salida",
        audio::Device::Mic => "micrófono",
    };
    format!("No se pudo aplicar a {target}: {reason}")
}

/// F10 R4-002: what the indicators show when the audio feed thread
/// cannot spawn. Degrades to an explicit unavailable snapshot — the bar
/// keeps running, no `expect` can take it down.
fn audio_feed_spawn_failure_state() -> audio::AudioState {
    let mut state = audio::AudioState::default();
    let reason = "audio feed thread unavailable".to_string();
    state.output.reason = Some(reason.clone());
    state.mic.reason = Some(reason);
    state
}

/// F10 (verifier round): what a drag in flight becomes at the release.
/// The pending value commits as one `SetVolume` only if the output is
/// STILL available — a snapshot that arrived mid-drag and killed the
/// device leaves the drag a fiction, and the release must not turn it
/// into a command (S2: never retry). `None` cancels silently.
fn audio_drag_commit(drag: Option<f64>, output: &audio::DeviceState) -> Option<f64> {
    match drag {
        Some(v) if output.available => Some(v),
        _ => None,
    }
}

/// T2 S3: minimum spacing between a drag's pointer-driven live writes. The
/// one-in-flight slot already bounds the queue at the source; the pace
/// only keeps a fast backend from spawning `wpctl` once per pointer event.
const AUDIO_LIVE_PACE: Duration = Duration::from_millis(100);

// --- F16 S7: the framed desktop's OSD panel -----------------------------

/// The OSD panel wheel's volume step: the reference's `volumeStep`
/// default (5%), in the slider's linear units — one `SetVolume` command
/// per step through the existing channel.
const OSD_WHEEL_VOLUME_STEP: f64 = 0.05;

/// The OSD panel wheel's brightness step: the reference services'
/// `brightnessIncrement` default (5), in the gamma rig's percent range —
/// written through `store_brightness`, never a second path.
const OSD_WHEEL_BRIGHTNESS_STEP: f32 = 5.0;

/// What an OSD panel press means (F16 S7). The gate is the F10 panel's
/// own drag-commit rule: an unavailable sink never retries, so its press
/// consumes silently — no drag begins, the dimmed column just sits.
/// Brightness is always live (the gamma rig owns it), and the panel has
/// no mic column (the reference default).
#[derive(Clone, Copy, Debug, PartialEq)]
enum OsdPress {
    /// Begin a volume drag from this column fraction (linear 0..=1).
    Volume(f64),
    /// Begin a brightness drag from this column fraction.
    Brightness(f64),
    /// Consumed: a dimmed column or no routable column under the press.
    Inert,
}

/// Pure so tests pin the routing without Wayland: a press on the panel
/// begins a drag only when the control is live (an unavailable sink's
/// column is inert — S2's never-retry rule, the F10 panel's verbatim).
fn osd_press_decision(slot: Option<(render::controls::SliderKind, f64)>, output_available: bool) -> OsdPress {
    use render::controls::SliderKind;
    let Some((kind, fraction)) = slot else {
        return OsdPress::Inert;
    };
    match kind {
        SliderKind::Volume if output_available => OsdPress::Volume(fraction),
        SliderKind::Volume => OsdPress::Inert,
        SliderKind::Brightness => OsdPress::Brightness(fraction),
        SliderKind::Mic => OsdPress::Inert,
    }
}

/// F16 S7: the volume command one wheel step means — the existing
/// `SetVolume` command at the stepped value, nothing from an unavailable
/// sink (never retries). `up` scrolls louder; the backend clamps again.
fn osd_wheel_volume(
    volume: Option<f64>,
    available: bool,
    up: bool,
) -> Option<audio::AudioCommand> {
    if !available {
        return None;
    }
    let current = volume.unwrap_or(0.0);
    let next = if up {
        current + OSD_WHEEL_VOLUME_STEP
    } else {
        current - OSD_WHEEL_VOLUME_STEP
    };
    Some(audio::AudioCommand::SetVolume(audio::Device::Output, next.clamp(0.0, 1.0)))
}

/// F16 S7: the brightness value one wheel step means, clamped into the
/// gamma rig's 20..=100 range — the value `store_brightness` writes.
fn osd_wheel_brightness(current: f32, up: bool) -> f32 {
    let next = if up {
        current + OSD_WHEEL_BRIGHTNESS_STEP
    } else {
        current - OSD_WHEEL_BRIGHTNESS_STEP
    };
    next.clamp(20.0, 100.0)
}

/// Which way one vertical axis event scrolls: toward more
/// (`Some(true)`), toward less (`Some(false)`), or nothing measurable
/// (`None`). The wheel reports whole steps in `value120`; a touchpad's
/// continuous `absolute` falls back by sign.
fn wheel_direction(vertical: AxisScroll) -> Option<bool> {
    let step = if vertical.value120 != 0 {
        f64::from(vertical.value120)
    } else {
        vertical.absolute
    };
    if step > 0.0 {
        Some(true)
    } else if step < 0.0 {
        Some(false)
    } else {
        None
    }
}

/// F16 S7: one OSD panel drag in flight — which frame's panel and which
/// slider. One pointer, so at most one at a time; the machines behind
/// it are the shell's shared [`AudioDrag`] and brightness latch, never
/// a second write path.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OsdDrag {
    frame: usize,
    kind: render::controls::SliderKind,
}

/// F16 T3: the popout's volume drag in flight (the OSD drag's mirror:
/// the frame whose published slider steers the shared AudioDrag).
#[derive(Clone, Copy, Debug, PartialEq)]
struct PopoutDrag {
    frame: usize,
}

/// F16 S15: the dashboard's seek drag in flight (the OSD drag's mirror:
/// the frame whose published groove steers, the exact player the groove
/// was drawn for, and the last pointer fraction).
#[derive(Clone, Debug, PartialEq)]
struct DashSeekDrag {
    frame: usize,
    identity: String,
    owner: String,
    fraction: f32,
}

/// The one paint pace every desktop slider shares (the display frame
/// cadence): motion records the latest value at once, but a strip paints at
/// most once per window. The hardware machines behind the sliders
/// ([`AudioDrag`], [`brightness::GammaState`]) coalesce their own writes to
/// the latest value at a bounded rate and guarantee the final one on
/// release, so a fast drag can never queue work.
const SLIDER_PACE: Duration = Duration::from_millis(16);

/// One slider event's answer: the latest pointer value (always recorded as
/// the local preview) and whether the caller should paint now. A `false`
/// paint means the pace window is closed and the value waits for
/// [`SliderGesture::pace_tick`].
#[derive(Clone, Copy, Debug, PartialEq)]
struct SliderStep {
    value: f64,
    paint: bool,
}

/// The ONE pointer rule every slider gesture follows (F16 S14):
///
/// - motion only records the LATEST value; the knob's local preview is that
///   value, never the backend echo;
/// - paint is paced to one per [`SLIDER_PACE`] window, so a burst of motion
///   events costs one repaint per frame, not one per event;
/// - the hardware write is the caller's machine ([`AudioDrag`]'s paced
///   tagged writes, the gamma rig's frame-paced ramp), always fed the latest
///   value and finalized once on release.
///
/// This is the production implementation the pointer handlers call and the
/// tests drive directly (no test mirror) — a press, a burst of motion and a
/// release are exactly the sequence the handlers perform.
#[derive(Debug, Default)]
struct SliderGesture {
    /// The pointer's latest value: the local preview the next paint shows.
    latest: Option<f64>,
    /// The value the last paint showed.
    painted: Option<f64>,
    /// When the last paint was issued (the pace window's start).
    last_paint: Option<Instant>,
    /// A paint is owed but the pace window is still closed.
    paint_owed: bool,
}

impl SliderGesture {
    fn new() -> Self {
        Self::default()
    }

    /// Whether a gesture is in flight (a press happened, no release yet).
    fn active(&self) -> bool {
        self.latest.is_some()
    }

    /// Whether a paced paint is still owed.
    fn owes_paint(&self) -> bool {
        self.paint_owed
    }

    /// The local preview: the pointer's latest value, regardless of what the
    /// backend has echoed.
    #[allow(dead_code)] // the preview query: production draws through the model, tests pin it
    fn preview(&self) -> Option<f64> {
        self.latest
    }

    /// A press: the value becomes both the preview and the first paint. The
    /// caller paints immediately (the press feedback) and feeds its machine.
    fn begin(&mut self, value: f64, now: Instant) -> SliderStep {
        self.latest = Some(value);
        self.painted = Some(value);
        self.last_paint = Some(now);
        self.paint_owed = false;
        SliderStep { value, paint: true }
    }

    /// Motion: always records the latest value; paints only when the pace
    /// window has elapsed since the last paint, otherwise marks it owed.
    fn motion(&mut self, value: f64, now: Instant) -> SliderStep {
        self.latest = Some(value);
        // Back on the value already on screen: nothing to paint, and any
        // earlier owed flush is superseded.
        if self.painted == Some(value) {
            self.paint_owed = false;
            return SliderStep { value, paint: false };
        }
        let due = self
            .last_paint
            .is_none_or(|at| now.saturating_duration_since(at) >= SLIDER_PACE);
        if due {
            self.painted = Some(value);
            self.last_paint = Some(now);
            self.paint_owed = false;
            SliderStep { value, paint: true }
        } else {
            self.paint_owed = true;
            SliderStep { value, paint: false }
        }
    }

    /// The pace timer fired: flush the latest owed value, if the window is
    /// really over. `None` means the caller should re-arm (the tick came
    /// early).
    fn pace_tick(&mut self, now: Instant) -> Option<SliderStep> {
        if !self.paint_owed {
            return None;
        }
        if let Some(at) = self.last_paint {
            if now.saturating_duration_since(at) < SLIDER_PACE {
                return None;
            }
        }
        let value = self.latest?;
        self.painted = Some(value);
        self.last_paint = Some(now);
        self.paint_owed = false;
        Some(SliderStep { value, paint: true })
    }

    /// The release (or a leave that finalizes like one): the latest preview
    /// is the final value, returned exactly once. A second end event finds
    /// no gesture and is a no-op.
    fn release(&mut self) -> Option<SliderStep> {
        let value = self.latest.take()?;
        self.painted = Some(value);
        self.paint_owed = false;
        Some(SliderStep { value, paint: true })
    }
}

/// F16 S14: the ONE volume-slider press both volume sliders share (the
/// right-edge OSD panel and the audio popout): the gesture starts, the
/// machine's preview starts with it, and the first tagged write goes out.
/// Starting the machine is what makes the following motions steerable —
/// without it every `move_to` is dropped and the slider cannot be dragged.
fn volume_slider_press(
    machine: &mut AudioDrag,
    gesture: &mut SliderGesture,
    fraction: f64,
    now: Instant,
) -> (SliderStep, audio::AudioCommand) {
    let step = gesture.begin(fraction, now);
    machine.start_drag(step.value);
    let command = machine.begin_live(step.value, now);
    (step, command)
}

/// F16 S14: the ONE volume-slider motion shared by both sliders: the
/// gesture records the latest value (the drawn preview) and the machine
/// coalesces the write to its own bounded pace.
fn volume_slider_motion(
    machine: &mut AudioDrag,
    gesture: &mut SliderGesture,
    fraction: f64,
    now: Instant,
) -> (SliderStep, Option<audio::AudioCommand>) {
    let step = gesture.motion(fraction, now);
    let command = machine.move_to(step.value, now);
    (step, command)
}

/// F16 S14: the ONE volume-slider release shared by both sliders: the
/// gesture's latest value is the final one, handed to the machine's
/// settle rules exactly once (a second end event finds no gesture).
fn volume_slider_release(
    machine: &mut AudioDrag,
    gesture: &mut SliderGesture,
    output: &audio::DeviceState,
) -> Option<audio::AudioCommand> {
    gesture.release();
    machine.finish(output)
}

/// T2 S3: the volume drag's write state machine — the ONE production
/// implementation the Shell drives and the tests drive directly (no test
/// mirror). Coalescing happens at the source: at most one tagged write is
/// in flight and at most one latest value is pending, so neither the
/// command channel nor the backend can ever accumulate a drag queue, no
/// matter how slow `wpctl` is. Completion is correlated by unique tag and
/// reported by the backend strictly after the write's resync snapshot
/// (success or failure), which is what releases the held display value —
/// never against an older snapshot, and never for unrelated failures
/// (mute writes carry no tag and never settle).
#[derive(Default)]
struct AudioDrag {
    /// Live preview: the pointer's fraction while the drag is active.
    drag: Option<f64>,
    /// The one in-flight write (tag, value), if the backend has it.
    inflight: Option<(u64, f64)>,
    /// The latest value waiting for the in-flight slot, with the tag its
    /// write will carry (allocated once; later moves overwrite the value).
    pending: Option<(u64, f64)>,
    /// The value + tag held for display between the release and its
    /// write's settlement.
    hold: Option<(u64, f64)>,
    /// When the last pointer-driven live write went out (pace floor).
    last_live: Option<Instant>,
    /// Set when the command channel rejected a send: the backend is gone;
    /// nothing is written until the next reset.
    dead: bool,
    /// Monotonic tag source — every write gets a unique one, ever.
    tags: u64,
}

impl AudioDrag {
    fn new() -> Self {
        Self::default()
    }

    fn next_tag(&mut self) -> u64 {
        self.tags += 1;
        self.tags
    }

    /// The value the panel draws: the live drag, else the held final.
    fn display(&self) -> Option<f64> {
        self.drag.or(self.hold.map(|(_, value)| value))
    }

    fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// A new gesture: the fresh press supersedes any held value and any
    /// queued intent of the previous one.
    fn start_drag(&mut self, value: f64) {
        self.drag = Some(value);
        self.hold = None;
        self.pending = None;
    }

    fn pace_ready(&self, now: Instant) -> bool {
        self.last_live
            .map_or(true, |at| now.saturating_duration_since(at) >= AUDIO_LIVE_PACE)
    }

    /// Arms the in-flight slot (consuming any pending intent's tag) and
    /// stamps the pace. The caller sends the returned command.
    fn begin_live(&mut self, value: f64, now: Instant) -> audio::AudioCommand {
        let tag = match self.pending.take() {
            Some((tag, _)) => tag, // the pending intent finally goes out
            None => self.next_tag(),
        };
        self.inflight = Some((tag, value));
        self.last_live = Some(now);
        audio::AudioCommand::DragVolume {
            device: audio::Device::Output,
            value,
            tag,
        }
    }

    /// Pointer moved: the preview follows, and at most one paced live
    /// write may start. Everything newer waits as THE single pending
    /// value. Returns the command to send, if any.
    fn move_to(&mut self, value: f64, now: Instant) -> Option<audio::AudioCommand> {
        if !self.dragging() || self.dead {
            return None;
        }
        self.drag = Some(value);
        // The exact latest intent is already covered.
        if self.pending.map(|(_, v)| v) == Some(value) {
            return None;
        }
        if self.pending.is_none() && self.inflight.map(|(_, v)| v) == Some(value) {
            return None;
        }
        // Slot free and pace elapsed: write now (a stale pending intent is
        // superseded by this newer value under its tag).
        if self.inflight.is_none() && self.pace_ready(now) {
            return Some(self.begin_live(value, now));
        }
        let tag = self.pending.map_or_else(|| self.next_tag(), |(tag, _)| tag);
        self.pending = Some((tag, value));
        None
    }

    /// The drag ends (release or leave — exactly once): the latest preview
    /// is the final value. It starts — or waits as — the last tagged
    /// write, and is held for display until its settlement. A dead output
    /// makes the pending value a fiction: nothing is committed (S2). A
    /// dead channel (rejected sends latched [`AudioDrag::dead`]) commits
    /// nothing either. Returns the command to send, if any.
    fn finish(&mut self, output: &audio::DeviceState) -> Option<audio::AudioCommand> {
        let value = audio_drag_commit(self.drag.take(), output)?;
        if self.dead {
            return None;
        }
        let tag = match self.pending.take() {
            Some((tag, _)) => tag, // the pending intent becomes the final
            None => self.next_tag(),
        };
        self.hold = Some((tag, value));
        if self.inflight.is_none() {
            self.inflight = Some((tag, value));
            return Some(audio::AudioCommand::DragVolume {
                device: audio::Device::Output,
                value,
                tag,
            });
        }
        self.pending = Some((tag, value));
        None
    }

    /// One resync snapshot landed. A snapshot that killed the output
    /// cancels the drag and everything held or pending — the release must
    /// have nothing stale to commit (S2) and nothing stale to hold. The
    /// in-flight write is forgotten too: its settlement carries a dead tag
    /// and changes nothing. Returns whether the display state changed (the
    /// caller redraws).
    fn on_state(&mut self, output: &audio::DeviceState) -> bool {
        if output.available {
            return false;
        }
        let changed = self.drag.is_some() || self.hold.is_some();
        self.drag = None;
        self.pending = None;
        self.hold = None;
        self.inflight = None;
        changed
    }

    /// The backend settled one tagged write — strictly after its resync
    /// snapshot (success) or the forced one (failure). A tag that does not
    /// match the in-flight write (stale, unknown, a dead gesture's) is
    /// ignored entirely; the matching one frees the slot, releases the
    /// hold when it waited for exactly this write, and dispatches the
    /// pending value — the queued final or the failure retry. Settle-
    /// driven sends need no pace gate: they space themselves by wpctl's
    /// own duration. Returns the command to send (if any) and whether the
    /// hold was released (the caller redraws).
    fn on_settled(&mut self, tag: u64, failed: bool) -> (Option<audio::AudioCommand>, bool) {
        let _ = failed; // the outcome rode the WriteFailed/State events
        // A stale or unknown settlement (an older gesture's write, a dead
        // gesture's straggler) must neither free the slot nor dispatch the
        // pending value: only the matching tag does.
        if self.inflight.as_ref().map(|(t, _)| *t) != Some(tag) {
            return (None, false);
        }
        self.inflight = None;
        let mut released = false;
        if self.hold.map(|(t, _)| t) == Some(tag) {
            self.hold = None;
            released = true;
        }
        let command = self.pending.take().map(|(tag, value)| {
            self.inflight = Some((tag, value));
            audio::AudioCommand::DragVolume {
                device: audio::Device::Output,
                value,
                tag,
            }
        });
        (command, released)
    }

    /// The command channel rejected a send — the backend is gone. Nothing
    /// will settle: drop every transient state and latch shut until the
    /// next reset. Deterministic, no retry storm.
    fn on_rejected(&mut self) {
        self.dead = true;
        self.drag = None;
        self.inflight = None;
        self.pending = None;
        self.hold = None;
    }

    /// A fresh context (panel opened, backend respawned or re-enabled):
    /// writes may start over. Tags keep counting — a straggler settlement
    /// of a previous session on the same backend can never collide with a
    /// new tag.
    fn reset(&mut self) {
        self.drag = None;
        self.inflight = None;
        self.pending = None;
        self.hold = None;
        self.last_live = None;
        self.dead = false;
    }
}

/// F10 (verifier round): where the open audio panel lives after removing
/// the bar at index `removed`. Bar indices are positions, not identities:
/// a host after the removed bar shifts down with its surface, the removed
/// host takes the panel with it, and a removal after the host is
/// irrelevant. `None` closes the panel.
fn audio_panel_host_after_removal(host: Option<usize>, removed: usize) -> Option<usize> {
    match host {
        None => None,
        Some(h) if h == removed => None,
        Some(h) if h > removed => Some(h - 1),
        Some(h) => Some(h),
    }
}

/// The same positional rule for the CLASSIC settings panel's host bar
/// (L8 S3 #11): a lower-index removal reindexes the host (the same bar
/// keeps hosting, enlarged canvas and all), the host's own removal
/// closes the panel, a removal after it is irrelevant.
fn settings_host_after_removal(host: Option<usize>, removed: usize) -> Option<usize> {
    audio_panel_host_after_removal(host, removed)
}

/// The same rule for the DESKTOP panel's host frame (L8 S3 #10): the
/// removed frame takes the open panel with it; later frames shift the
/// host index down.
fn settings_host_after_frame_removal(host: Option<usize>, removed: usize) -> Option<usize> {
    match host {
        None => None,
        Some(h) if h == removed => None,
        Some(h) if h > removed => Some(h - 1),
        Some(h) => Some(h),
    }
}

/// The settings sheet's draw license (L8 S3 #4): only a configure
/// matching the requested size may draw — a buffer attached before the
/// first ack (or sized for a stale request) is a layer-shell protocol
/// error risk.
fn settings_draw_size(
    configured: Option<(u32, u32)>,
    wanted: (u32, u32),
) -> Option<(u32, u32)> {
    configured.filter(|size| *size == wanted)
}

/// Whether the sheet's layer surface must REBIND (L8 S3 #9): it binds on
/// first use, keeps its bound output, and a different frame's output
/// means a fresh surface — a closed sheet kept its old output's layer
/// and a press on another monitor reused the wrong one.
fn settings_layer_needs_rebind(bound: Option<&str>, wanted: Option<&str>) -> bool {
    bound != wanted
}

/// One reused sheet's open plan (F17 T6 S5): `(fresh null commit, resize
/// commit)`. Every desktop close parks the sheet (1x1 + null-buffer
/// unmap), and a parked surface is back in the compositor's initial
/// configure stage — the reopen must re-arm the handshake with a fresh
/// null commit before the resize, so the compositor's answering
/// configure licenses the draw ([`settings_draw_size`]). A live sheet
/// (gear pressed while the panel is open) only resizes on a real size
/// change. Pure so tests pin every close path's reopen.
fn settings_reuse_plan(
    parked: bool,
    configured: Option<(u32, u32)>,
    wanted: (u32, u32),
) -> (bool, bool) {
    if parked {
        (true, true)
    } else {
        (false, configured != Some(wanted))
    }
}

/// One wire-level step of a sheet open, in commit order. Pure data so
/// [`settings_sheet_requests`] pins the exact request sequence the
/// interpreter in [`Shell::ensure_settings_surface`] puts on the wire,
/// and the L32 test can replay it against a smithay-faithful server
/// model (the sheet is always top-anchored; the layer, margins, zone
/// and interactivity ride the [`SheetStep::CreationState`] step).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetStep {
    /// Re-assert the sheet's COMPLETE creation state (S22): layer TOP,
    /// anchor TOP, no keyboard interactivity, exclusive zone -1, the
    /// open's margins. The unmap reset drops every one of them — the
    /// pending layer included — so a remap without this step opens at
    /// the Background default, under the windows.
    CreationState,
    /// Request a size (the re-arm's 1x1 or the open's real size).
    Size(u32, u32),
    /// wl_surface.attach(None): the explicit no-buffer marker the
    /// re-arm commit rides.
    AttachNone,
    /// A commit without a buffer (the re-arm unmap or the sizing
    /// commit that licenses the following configure).
    Commit,
}

/// The exact wire order one sheet open emits. The compositor RESETS a
/// layer surface's pending state to the defaults (no anchor, 0x0) when
/// the surface unmaps (smithay's `got_unmapped` handler, the layer
/// shell niri links: `*guard_layer.pending() = Default::default()`),
/// so a parked sheet's first commit MUST ride a re-asserted valid
/// state — anchor and 1x1 size before the null commit — never the
/// bare defaults (L32: "width 0 requested without setting left and
/// right anchors"). Pure so the sequence is replayable.
fn settings_sheet_requests(
    parked: bool,
    configured: Option<(u32, u32)>,
    wanted: (u32, u32),
) -> Vec<SheetStep> {
    let (fresh_map, resize) = settings_reuse_plan(parked, configured, wanted);
    let mut steps = Vec::new();
    if fresh_map {
        // RE-ARM (parked sheet): the unmap reset the compositor's
        // pending layer state to the defaults — anchor, size, margins,
        // zone, keyboard AND the layer itself — so the re-arm commit
        // must ride a re-asserted VALID state — the sheet's complete
        // creation state and a 1x1 size before the null commit — never
        // the bare defaults (L32: "width 0 requested without setting
        // left and right anchors"; S22: a sheet remapping at Background
        // opens under the windows). The null commit then re-arms the
        // initial configure handshake exactly as F17 T6 S5 intended.
        steps.push(SheetStep::CreationState);
        steps.push(SheetStep::Size(1, 1));
        steps.push(SheetStep::AttachNone);
        steps.push(SheetStep::Commit);
    }
    steps.push(SheetStep::CreationState);
    if resize {
        steps.push(SheetStep::Size(wanted.0, wanted.1));
        steps.push(SheetStep::Commit);
    }
    steps
}

/// F10: tags one backend's events with its spawn generation on the way
/// into the shared channel. The backend sends into a fresh, never-
/// registered calloop channel; this thread blocks on [`Channel::recv`]
/// (no event loop involved) and re-sends every event tagged. It exits
/// when the backend stops (the last sender drops) — one live forwarder
/// per generation, nothing to reap. The tag has to be added outside
/// `audio::spawn`: the backend sends plain events on the sender it is
/// given, and re-registering the calloop source per spawn is impossible
/// (the loop handle cannot be stored in `Shell`). Returns `None` when
/// the thread cannot spawn (R4-002): the caller degrades to explicit
/// unavailable states instead of panicking the bar.
fn spawn_audio_feed_thread(
    generation: u64,
    events: Sender<(u64, audio::AudioEvent)>,
) -> Option<Sender<audio::AudioEvent>> {
    let (tx, rx) = channel::<audio::AudioEvent>();
    std::thread::Builder::new()
        .name(format!("oh-shell-audio-feed-{generation}"))
        .spawn(move || {
            while let Ok(event) = rx.recv() {
                if events.send((generation, event)).is_err() {
                    break; // session over: the shared channel is gone
                }
            }
        })
        .ok()
        .map(|_| tx)
}

/// F11 S2: tags media backend events with the spawn generation on the way
/// into the shared feed, exactly like [`spawn_audio_feed_thread`]. The
/// media backend sends plain events on the sender [`media::spawn`] is
/// given; this thread forwards them tagged and exits when the backend
/// stops (the backend's senders drop on shutdown — its receiver-loss
/// contract). `None` when the thread cannot spawn: the caller degrades
/// to an empty player list (the island hides) instead of taking the bar
/// down.
fn spawn_media_feed_thread(
    generation: u64,
    events: Sender<(u64, media::MediaEvent)>,
) -> Option<Sender<media::MediaEvent>> {
    let (tx, rx) = channel::<media::MediaEvent>();
    std::thread::Builder::new()
        .name(format!("oh-shell-media-feed-{generation}"))
        .spawn(move || {
            while let Ok(event) = rx.recv() {
                if events.send((generation, event)).is_err() {
                    break; // session over: the shared channel is gone
                }
            }
        })
        .ok()
        .map(|_| tx)
}

/// One left-click on a tray icon, routed to the activation worker.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ActivateRequest {
    service: String,
    path: String,
}

/// Spawns the tray-activation worker and returns its request sender.
///
/// SNI `Activate` is a D-Bus call, so it runs on its own thread with its own
/// blocking session connection: a click never touches the event loop, and a
/// dead item or bus only costs one failed call. The worker reconnects lazily
/// after a failure.
fn spawn_tray_activator() -> std::sync::mpsc::Sender<ActivateRequest> {
    let (tx, rx) = std::sync::mpsc::channel::<ActivateRequest>();
    std::thread::spawn(move || {
        let mut connection: Option<zbus::blocking::Connection> = None;
        while let Ok(request) = rx.recv() {
            let conn = match connection.take() {
                Some(conn) => conn,
                None => match zbus::blocking::Connection::session() {
                    Ok(conn) => conn,
                    Err(err) => {
                        eprintln!("oh-shell tray: cannot connect to activate: {err:#}");
                        continue;
                    }
                },
            };
            let result = conn.call_method(
                Some(request.service.as_str()),
                request.path.as_str(),
                Some(tray::ITEM_INTERFACE),
                "Activate",
                &(0i32, 0i32),
            );
            match result {
                Ok(_) => connection = Some(conn),
                Err(err) => eprintln!(
                    "oh-shell tray: Activate on {}{} failed: {err:#}",
                    request.service, request.path
                ),
            }
        }
    });
    tx
}

/// One command for the tray-menu worker.
enum MenuCommand {
    /// Open the menu of the SNI item at `service`+`path`.
    Open { service: String, path: String },
    /// Send a DBusMenu `clicked` event for item `id`.
    Click(u32),
    /// The popup closed: stop the signal watch.
    Close,
}

/// Handle to the tray-menu worker, kept by the event loop state.
#[derive(Clone)]
struct MenuHandle(std::sync::mpsc::Sender<MenuCommand>);

impl MenuHandle {
    fn open(&self, service: String, path: String) {
        let _ = self.0.send(MenuCommand::Open { service, path });
    }

    fn click(&self, id: u32) {
        let _ = self.0.send(MenuCommand::Click(id));
    }

    fn close(&self) {
        let _ = self.0.send(MenuCommand::Close);
    }
}

/// Spawns the DBusMenu worker and returns its handle.
///
/// Like the tray activator, all D-Bus work (opening a menu, fetching its
/// layout, dispatching clicks) happens on this thread with its own blocking
/// session connection: the event loop never blocks on the bus.
fn spawn_menu_worker(events: Sender<menu::MenuEvent>) -> MenuHandle {
    let (tx, rx) = std::sync::mpsc::channel::<MenuCommand>();
    std::thread::spawn(move || {
        let mut connection: Option<zbus::blocking::Connection> = None;
        let mut current: Option<menu::MenuClient> = None;
        // Generation of the open menu: a watch thread stops once it changes.
        let generation = Arc::new(AtomicU64::new(0));
        while let Ok(command) = rx.recv() {
            match command {
                MenuCommand::Open { service, path } => {
                    let Some(conn) = menu_connection(&mut connection) else {
                        continue;
                    };
                    let client = menu::MenuClient::new(&conn, service, path);
                    current = Some(client.clone());
                    let mine = generation.fetch_add(1, Ordering::SeqCst) + 1;
                    spawn_menu_watch(client, events.clone(), generation.clone(), mine);
                }
                MenuCommand::Click(id) => {
                    if let Some(client) = &current {
                        if let Err(err) = client.click(id) {
                            eprintln!("oh-shell menu: {err:#}");
                        }
                    }
                }
                MenuCommand::Close => {
                    generation.fetch_add(1, Ordering::SeqCst);
                    current = None;
                }
            }
        }
    });
    MenuHandle(tx)
}

/// One reusable blocking session connection for the menu worker.
fn menu_connection(
    slot: &mut Option<zbus::blocking::Connection>,
) -> Option<zbus::blocking::Connection> {
    if slot.is_none() {
        match zbus::blocking::Connection::session() {
            Ok(conn) => *slot = Some(conn),
            Err(err) => {
                eprintln!("oh-shell menu: cannot connect to the session bus: {err:#}");
                return None;
            }
        }
    }
    slot.clone()
}

/// Keeps one menu's signal watch alive while its popup is open.
///
/// `menu::watch` ends when the bus connection drops or the event channel
/// closes (it does not reconnect itself, F3 L2), so the wiring respawns it as
/// long as this menu is the current one. A short pause between respawns keeps
/// a dead menu from spinning the thread.
fn spawn_menu_watch(
    client: menu::MenuClient,
    events: Sender<menu::MenuEvent>,
    generation: Arc<AtomicU64>,
    mine: u64,
) {
    std::thread::spawn(move || {
        while generation.load(Ordering::SeqCst) == mine {
            if let Err(err) = menu::watch(client.clone(), events.clone()) {
                eprintln!("oh-shell menu: watch ended: {err:#}");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
}

/// Creates one bar layer surface on `output` (None = compositor's choice)
/// and appends its state. The pool is sized to the bar canvas, not
/// panel-max: shm pages become resident once written and SCT pools are
/// grow-only, so panel-height headroom would sit in RSS forever. Panel
/// draws grow the pool automatically; close_settings_panel swaps it back
/// down (see pending_pool_shrink).
fn create_bar(
    bars: &mut Vec<BarState>,
    shm: &Shm,
    bar_height: u32,
    scale: u32,
    output_state: &OutputState,
    qh: &QueueHandle<Shell>,
    compositor: &CompositorState,
    layer_shell: &LayerShell,
    output: Option<&wl_output::WlOutput>,
) -> Result<()> {
    let surface = compositor.create_surface(qh);
    let layer = layer_shell.create_layer_surface(qh, surface, Layer::Top, Some("oh-shell"), output);
    layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
    let initial_h = if std::env::var("OH_SHELL_TEST_POPUP").is_ok() {
        render::BAR_HEIGHT_POPUP
    } else {
        bar_height
    };
    // The one layer-surface rule: a zero height without top+bottom anchors is
    // a protocol error. A zero bar height is a degenerate config; request one
    // pixel instead of killing the client.
    let initial_h = initial_h.max(1);
    layer.set_size(0, initial_h); // width 0 = full output width
    layer.set_exclusive_zone(bar_height as i32);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    // Initial commit without a buffer; the compositor answers with a configure.
    desktop::window::commit_checked(&layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, initial_h));
    let output_name = output.and_then(|o| output_state.info(o).and_then(|i| i.name));
    let pool = SlotPool::new(
        (MAX_POOL_WIDTH * bar_height * 4 * POOL_SLOTS * scale) as usize,
        shm,
    )
    .context("failed to create shm pool")?;
    bars.push(BarState {
        output: output.cloned(),
        output_name,
        layer,
        pool,
        pending_pool_shrink: None,
        width: 1,
        height: bar_height,
        requested: RequestedGeometry::new(initial_h, bar_height as i32),
        dirty: true,
        frame_pending: false,
        auto_hidden: false,
        revealed: false,
        revealed_at: None,
        layout: None,
        scratch: None,
    });
    Ok(())
}

/// `OH_SHELL_OUTPUT` pins the bar set to one named output; unset = all
/// outputs. The settings-panel test hooks may still pin a single bar via
/// the same variable.
fn output_wanted(name: Option<&str>) -> bool {
    output_wanted_pinned(name, std::env::var("OH_SHELL_OUTPUT").ok().as_deref())
}

/// The pin check as a pure function (`wanted` is the resolved
/// `OH_SHELL_OUTPUT`, if any) so tests pin it without touching the env.
fn output_wanted_pinned(name: Option<&str>, wanted: Option<&str>) -> bool {
    match wanted {
        Some(wanted) => name == Some(wanted),
        None => true,
    }
}

/// The reload/hotplug reconciliation filter: a surface set exists for an
/// output only when the `OH_SHELL_OUTPUT` pin names it AND the config
/// enables it (the startup discovery rules, restated for reload).
fn output_in_reload(
    name: Option<&str>,
    wanted: Option<&str>,
    outputs: &std::collections::BTreeMap<String, config::OutputConfig>,
) -> bool {
    output_wanted_pinned(name, wanted) && output_enabled_in_config(outputs, name)
}

/// `[output."NAME"] enabled`: an output absent from the config gets a bar
/// (F6, per-output visibility).
fn output_enabled_in_config(
    outputs: &std::collections::BTreeMap<String, config::OutputConfig>,
    name: Option<&str>,
) -> bool {
    match name {
        None => true,
        Some(name) => outputs.get(name).map_or(true, |o| o.enabled),
    }
}

/// F15 T4: whether the framed desktop replaced the horizontal bars.
impl Shell {
    fn desktop_enabled(&self) -> bool {
        self.bar_config.document.desktop.enabled
    }
}

/// The output every secondary surface (banner, OSD, future menu) rides:
/// the first desktop frame in desktop mode, else the first bar's.
fn primary_surface_output(state: &Shell) -> Option<wl_output::WlOutput> {
    state
        .desktop_frames
        .first()
        .and_then(|frame| frame.output().cloned())
        .or_else(|| state.bars.first().and_then(|bar| bar.output.clone()))
}

/// F15 T4: creates the framed desktop's strip set for one output. Takes
/// the shell's parts like [`create_bar`] does — disjoint borrows, so the
/// reload/hotplug paths can call it while holding compositor/layer_shell.
/// The output's logical size may not be known before its first mode event;
/// the guess is corrected by the first configure (the fill placement
/// reveals the true extents). Like [`create_bar`], runs before the event
/// loop at startup and from hotplug/reload paths afterwards.
#[allow(clippy::too_many_arguments)]
/// R3-1: the most reliable logical screen size for one output — the
/// reported logical size (zxdg_output, often absent), else the current
/// wl_output mode adjusted for transform and scale.
fn output_screen_size(info: &OutputInfo) -> Option<(u32, u32)> {
    let mode = info
        .modes
        .iter()
        .find(|mode| mode.current)
        .map(|mode| mode.dimensions);
    resolved_screen(info.logical_size, mode, info.scale_factor, info.transform)
}

fn create_desktop_frame(
    frames: &mut Vec<desktop::window::DesktopFrame>,
    output_state: &OutputState,
    shm: &Shm,
    scale: u32,
    config: &render::BarConfig,
    qh: &QueueHandle<Shell>,
    compositor: &CompositorState,
    layer_shell: &LayerShell,
    output: Option<&wl_output::WlOutput>,
) -> Result<()> {
    let output_name = output.and_then(|o| output_state.info(o).and_then(|i| i.name));
    // The output's size may not be known before its first mode event; the
    // guess is only a starting point — the reliable size reconciles it
    // later (update_output / surface_enter / reload) and configure
    // adoption stays clamped to it.
    let screen = output
        .and_then(|o| output_state.info(o))
        .and_then(|info| output_screen_size(&info))
        .unwrap_or((1920, 1080));
    let mut frame = desktop::window::DesktopFrame::new(
        compositor,
        layer_shell,
        shm,
        qh,
        output.cloned(),
        output_name,
        screen,
        scale,
        config,
    );
    // F15 T8: the launcher page's typed state — the F12 catalog, loaded
    // once per process and fed to every frame the shell creates (the
    // shared ranker lives in the catalog itself).
    frame.set_launcher_catalog(launcher_catalog().clone());
    frames.push(frame);
    Ok(())
}

/// F15 T5: drawer render cadence while a leg animates — the reference's
/// per-frame `cx.animate` rendered as a bounded event-loop deadline.
/// Idle frames arm nothing.
const DRAWER_PACE: Duration = Duration::from_millis(16);

/// F15 T5: the delay until the next drawer drive for one frame's state,
/// pure so tests pin the cadence: an in-flight leg paces at
/// [`DRAWER_PACE`]; a lone armed grace waits for its exact deadline;
/// an idle state delays nothing. `None` = do not wake.
fn drawer_frame_delay(now: Duration, drawers: &desktop::drawer::DrawerState) -> Option<Duration> {
    let wakeup = drawers.next_wakeup()?;
    let remaining = wakeup.saturating_sub(now);
    Some(if drawers.is_animating() { remaining.min(DRAWER_PACE) } else { remaining })
}

/// F15 T5: the drawer one rail target's press opens — the reference
/// bindings (the clock and the dashboard button open the dashboard, the
/// power button opens the session, the bell opens the notifications).
/// `None` = still reserved until its desktop surface lands (Layout's
/// compositor state). F15 T7: the status pill's reservation is complete
/// — it opens the controls drawer (T7's control center).
fn rail_drawer_target(target: &render::rail::RailTarget) -> Option<desktop::drawer::Drawer> {
    match target {
        render::rail::RailTarget::Clock | render::rail::RailTarget::Dashboard => {
            Some(desktop::drawer::Drawer::Dashboard)
        }
        render::rail::RailTarget::Session => Some(desktop::drawer::Drawer::Session),
        render::rail::RailTarget::Notifications => Some(desktop::drawer::Drawer::Notifications),
        render::rail::RailTarget::Status => Some(desktop::drawer::Drawer::Controls),
        // F16 T3 (S1): the logo toggles the bottom launcher drawer on
        // click; hover opens nothing (rail_popout_focus's rule).
        render::rail::RailTarget::Launcher => Some(desktop::drawer::Drawer::Launcher),
        _ => None,
    }
}

/// F16 S10: the menu identity `(service, object path)` of the tray item
/// `key`, or `None` when the item vanished or carries no menu. A popout
/// is bound to this identity: membership changes re-decide it.
fn tray_menu_identity(items: &[tray::TrayItem], key: &str) -> Option<(String, String)> {
    items.iter().find(|item| item.key == key).and_then(|item| {
        item.menu
            .clone()
            .map(|path| (item.service.clone(), path))
    })
}

/// Whether one tray item's hover routes its DBusMenu: the SNI `Menu`
/// property decides, except an identity this frame already saw answer
/// EMPTY — the title tip is the honest answer from then on (F17 T11 S14:
/// the live Cachy-Update applet exports `Menu=/MenuBar` whose layout is
/// permanently empty, so the property alone stranded the popout after one
/// show). Pure so tests pin it.
fn tray_hover_has_menu(menu: Option<(&str, &str)>, known_empty: Option<(&str, &str)>) -> bool {
    match (menu, known_empty) {
        (Some(_), None) => true,
        (Some(identity), Some(empty)) => identity != empty,
        (None, _) => false,
    }
}

/// F16 T3 (S1): the popout one rail item's HOVER opens — the reference
/// `checkPopout`'s rules: speaker/mic open the audio popout, the active
/// window opens its popout (a "Desktop" rail opens nothing), a tray item
/// with a menu opens its menu; every other item (the logo and power
/// included) opens nothing. Pure so tests pin it.
fn rail_popout_focus(
    target: &render::rail::RailTarget,
    focused_app: &str,
    tray_has_menu: bool,
    tray_menu_enabled: bool,
) -> Option<desktop::popout::Popout> {
    match target {
        render::rail::RailTarget::Audio { device } => {
            Some(desktop::popout::Popout::Audio { device: *device })
        }
        // F18 T1 (S2/S3): the battery and power-profile slots open the
        // shared power panel (the slots only exist while their state
        // does, so the box always has something to draw).
        render::rail::RailTarget::Battery | render::rail::RailTarget::PowerProfile => {
            Some(desktop::popout::Popout::Power)
        }
        // F18 T2 (S4): the Wi-Fi slot opens its own panel (the radio
        // switch, network rows, password entry).
        render::rail::RailTarget::Wifi => Some(desktop::popout::Popout::Wifi),
        // F18 T3 (S5): the Bluetooth slot opens its own panel (the
        // radio switch, the device rows; the scan rides its openness).
        render::rail::RailTarget::Bluetooth => Some(desktop::popout::Popout::Bluetooth),
        render::rail::RailTarget::ActiveWindow if !focused_app.is_empty() => {
            Some(desktop::popout::Popout::ActiveWindow)
        }
        // F17 T6 S6: every tray entry answers a hover — a menu opens
        // the item's menu, a menu-less entry (the live session's
        // Cachy-Update applet carries no DBusMenu) opens its Title tip
        // instead.
        render::rail::RailTarget::Tray { key } if tray_menu_enabled => {
            if tray_has_menu {
                Some(desktop::popout::Popout::TrayMenu { key: key.clone() })
            } else {
                Some(desktop::popout::Popout::TrayTip { key: key.clone() })
            }
        }
        _ => None,
    }
}

/// One popout page press's decision, pure so tests pin it — the pages
/// route through EXISTING paths only: a device row switches the default
/// through the audio backend's own command, a menu leaf sends the
/// DBusMenu click, a parent row expands in place, the Back row pops, and
/// the volume slider starts the shared AudioDrag (the OSD's rule).
#[derive(Clone, Debug, PartialEq)]
enum PopoutPress {
    Device { device: audio::Device, name: String },
    /// F18 T1 (S3): a profile radio row press; the state gate decides
    /// whether it reaches the bus.
    Profile { name: String },
    Volume { fraction: f64 },
    MenuClick { id: u32 },
    MenuSubmenu { id: u32 },
    MenuBack,
    /// F18 T2 (S4): the Wi-Fi radio switch row.
    WifiToggle,
    /// F18 T2 (S4): a network row's press (the row decision runs in
    /// [`Self::wifi_row_press`]). The row identity is the network's
    /// RAW SSID bytes — the lossy display string can collide across
    /// distinct SSIDs, the raw bytes never do.
    WifiRow { ssid_bytes: Vec<u8> },
    /// F18 T3 (S5): the Bluetooth radio switch row.
    BluetoothToggle,
    /// F18 T3 (S5): a device row's press. The row identity is the
    /// device's OBJECT PATH (the display label can collide; the path
    /// never does).
    BluetoothRow { path: String },
    /// The password entry's submit/cancel rows.
    WifiEntrySubmit,
    WifiEntryCancel,
    Inert,
}

/// F18 T2 (S4): one network row press's decision, pure so tests pin it
/// — connected disconnects, a saved profile activates, an open network
/// adds+activates minimal settings, a secured UNSAVED network opens
/// the password entry, and unsupported security (802.1X/WEP) does
/// nothing (the row renders without a slot at all).
#[derive(Clone, Debug, PartialEq, Eq)]
enum WifiRowAction {
    Disconnect { device: String },
    Connect { ssid: Vec<u8>, ap: String, device: String, saved_path: Option<String> },
    OpenEntry { ssid: String, ssid_bytes: Vec<u8>, ap: String, device: String, sae: bool },
    Nothing,
}

/// F18 T5 (S6): which surface hosts the open password entry — the
/// framed desktop's frame strip (the popout path) or a classic bar's
/// layer surface (the status-panel path). The host decides both where
/// the keyboard grab is taken and how it comes down; the release always
/// rides the same shared path so no close path can strand the grab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WifiEntryHost {
    Frame(usize),
    Bar(usize),
}

/// F18 T5 (S6): the grab invariant's classic-bar arm — the entry page
/// is visible exactly while the bar's status panel is still open on
/// Wi-Fi. Anything else (another panel kind, closed) hides the page,
/// and the grab must come down with it.
fn wifi_entry_page_visible_on_bar(open: Option<render::StatusPanelKind>) -> bool {
    open == Some(render::StatusPanelKind::Wifi)
}

/// F18 T5 (S6): one classic status-panel row press's decision, pure so
/// tests pin it — the desktop popout's slots route to the SAME actions:
/// profile rows switch, radio toggles write through the workers, the
/// entry's rows submit/cancel, and an audio/menu slot (impossible on
/// these pages) stays inert.
#[derive(Clone, Debug, PartialEq)]
enum StatusPanelPress {
    Profile { name: String },
    WifiToggle,
    BluetoothToggle,
    BluetoothRow { path: String },
    WifiRow { ssid_bytes: Vec<u8> },
    WifiEntrySubmit,
    WifiEntryCancel,
    Inert,
}

fn status_panel_press_decision(
    slot: Option<&render::popout::Slot>,
    x: f32,
    y: f32,
    panel: &render::StatusPanelLayout,
) -> StatusPanelPress {
    // A press outside the card closes the panel (the audio panel's
    // outside rule); inside without a row it is consumed (the popout's
    // rule). The slot lookup happened before this call.
    if !render::rect_contains(panel.rect, x, y) {
        return StatusPanelPress::Inert;
    }
    match slot {
        Some(render::popout::Slot::Profile { name }) => StatusPanelPress::Profile { name: name.clone() },
        Some(render::popout::Slot::WifiToggle) => StatusPanelPress::WifiToggle,
        Some(render::popout::Slot::BluetoothToggle) => StatusPanelPress::BluetoothToggle,
        Some(render::popout::Slot::BluetoothRow { path }) => StatusPanelPress::BluetoothRow { path: path.clone() },
        Some(render::popout::Slot::NetworkPress { ssid_bytes }) => StatusPanelPress::WifiRow { ssid_bytes: ssid_bytes.clone() },
        Some(render::popout::Slot::EntrySubmit) => StatusPanelPress::WifiEntrySubmit,
        Some(render::popout::Slot::EntryCancel) => StatusPanelPress::WifiEntryCancel,
        _ => StatusPanelPress::Inert,
    }
}

fn wifi_row_decision(state: &Option<wifi::WifiState>, ssid_bytes: &[u8]) -> WifiRowAction {
    let Some(state) = state else {
        return WifiRowAction::Nothing;
    };
    // Resolve by RAW SSID bytes: distinct SSIDs can render the same
    // lossy display string; only the raw bytes identify a row.
    let Some(network) = state.networks.iter().find(|entry| entry.ssid_bytes == ssid_bytes) else {
        return WifiRowAction::Nothing;
    };
    if !wifi::connectable(network.security) {
        return WifiRowAction::Nothing;
    }
    if network.connected {
        return WifiRowAction::Disconnect { device: network.device.clone() };
    }
    if let Some(saved_path) = network.saved_path.clone() {
        return WifiRowAction::Connect {
            ssid: network.ssid_bytes.clone(),
            ap: network.ap.clone(),
            device: network.device.clone(),
            saved_path: Some(saved_path),
        };
    }
    match network.security {
        wifi::Security::Open => WifiRowAction::Connect {
            ssid: network.ssid_bytes.clone(),
            ap: network.ap.clone(),
            device: network.device.clone(),
            saved_path: None,
        },
        wifi::Security::Psk => WifiRowAction::OpenEntry {
            ssid: network.ssid.clone(),
            ssid_bytes: network.ssid_bytes.clone(),
            ap: network.ap.clone(),
            device: network.device.clone(),
            sae: false,
        },
        wifi::Security::Sae => WifiRowAction::OpenEntry {
            ssid: network.ssid.clone(),
            ssid_bytes: network.ssid_bytes.clone(),
            ap: network.ap.clone(),
            device: network.device.clone(),
            sae: true,
        },
        wifi::Security::Unsupported => WifiRowAction::Nothing,
    }
}

/// F18 T1 (S3): one profile row press's gate, pure so tests pin it —
/// the state must exist, the name must be one the daemon offers, and
/// an already-active profile is a no-op (the radio row's own rule).
/// The write itself goes through the command worker; the UI state
/// converges through the daemon's own echo, never optimistically.
fn power_profile_switch(
    state: &Option<power::ProfilesState>,
    name: &str,
) -> Option<power::PowerCommand> {
    let state = state.as_ref()?;
    if !state.available.iter().any(|offered| offered == name) {
        return None;
    }
    if state.active == name {
        return None;
    }
    Some(power::PowerCommand::SetProfile(name.to_string()))
}

fn popout_press_decision(
    slot: Option<desktop::window::PopoutSlot>,
    tree: Option<&menu::MenuTree>,
) -> PopoutPress {
    match slot {
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::Device { device, name })) => {
            PopoutPress::Device { device, name }
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::Menu { id })) => {
            match tree.and_then(|tree| tree.find(id)) {
                Some(node) if node.opens_submenu() => PopoutPress::MenuSubmenu { id },
                Some(_) => PopoutPress::MenuClick { id },
                // A row the stored tree does not list stays inert
                // (fail-closed, the drawn rows' rule).
                None => PopoutPress::Inert,
            }
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::Profile { name })) => {
            PopoutPress::Profile { name }
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::WifiToggle)) => {
            PopoutPress::WifiToggle
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::BluetoothToggle)) => {
            PopoutPress::BluetoothToggle
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::BluetoothRow { path })) => {
            PopoutPress::BluetoothRow { path }
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::NetworkPress {
            ssid_bytes,
        })) => {
            PopoutPress::WifiRow { ssid_bytes }
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::EntrySubmit)) => {
            PopoutPress::WifiEntrySubmit
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::EntryCancel)) => {
            PopoutPress::WifiEntryCancel
        }
        Some(desktop::window::PopoutSlot::Row(render::popout::Slot::Back)) => PopoutPress::MenuBack,
        Some(desktop::window::PopoutSlot::Volume(fraction)) => PopoutPress::Volume { fraction },
        None => PopoutPress::Inert,
    }
}

// --- F15 T8: the bottom launcher's live wiring ---------------------------

/// F15 T8: the launcher page's app source, loaded once per process — the
/// F12 catalog's own discovery (`XDG_DATA_*` walk, OnlyShowIn filters,
/// deterministic name order). F16 T4: the catalog is ALSO the drawer's
/// ranker input — the drawer's typed state re-runs the catalog's own
/// `search_indices_into` (the exact match the oh-launcher overlay uses;
/// the overlay re-runs a fresh catalog on every open, this startup
/// snapshot is the documented divergence).
static LAUNCHER_CATALOG: OnceLock<launcher_catalog::Catalog> = OnceLock::new();

/// F15 T8: the catalog behind the launcher page, loaded on first use.
/// A HOME-less or app-less machine degrades to an empty catalog — the
/// page draws the reference's own "No results" state and typing still
/// works; a later process start may see the apps.
fn launcher_catalog() -> &'static launcher_catalog::Catalog {
    LAUNCHER_CATALOG.get_or_init(|| launcher_catalog::Catalog::from_env())
}

/// S10: the desktop-entry names behind the rail's app label, built once
/// from the launcher catalog (the same discovery the launcher page
/// ranks) and keyed by the app-id shapes [`app_name_map`] pins.
static APP_NAMES: OnceLock<std::collections::HashMap<String, String>> = OnceLock::new();

fn app_names() -> &'static std::collections::HashMap<String, String> {
    APP_NAMES.get_or_init(|| app_name_map(&launcher_catalog().entries))
}

/// F15 T8: one launcher page press's decision, pure so tests pin it —
/// the page routes through EXISTING paths only. An entry row resolves
/// against the catalog the page was drawn from and launches that
/// entry's desktop path through the oh-launcher launch seam (`gio
/// launch`, the F12 rule: never `Exec=` here); a key the catalog does
/// not list stays inert (fail-closed, the drawn-row rule). F16 T4: the
/// field routes NOTHING — the keyboard already sits on the strip while
/// the drawer is open, so the overlay spawn is gone; a press the page
/// routes nowhere is the click-outside dismissal's business, not the
/// field's.
#[derive(Clone, Debug, PartialEq)]
enum LauncherPress {
    Launch { key: String, desktop_path: PathBuf },
    /// F16 T5: an action row click, by the action's stable id.
    Action(String),
    /// F16 T5: a wallpaper pick — the carousel's click, resolved to the
    /// image path at draw time.
    PickWallpaper { path: PathBuf },
    Inert,
}

fn launcher_press_decision(
    slot: Option<desktop::window::LauncherSlot>,
    apps: &[launcher_catalog::AppEntry],
) -> LauncherPress {
    match slot {
        Some(desktop::window::LauncherSlot::App(key)) => apps
            .iter()
            .find(|app| app.id == key)
            .map_or(LauncherPress::Inert, |app| LauncherPress::Launch {
                key: app.id.clone(),
                desktop_path: app.desktop_path.clone(),
            }),
        // F16 T5: a thumbnail press picks that image (the pin flow),
        // exactly like Enter on the carousel's selection.
        Some(desktop::window::LauncherSlot::Action(id)) => LauncherPress::Action(id),
        Some(desktop::window::LauncherSlot::Wallpaper(path)) => {
            LauncherPress::PickWallpaper { path }
        }
        None => LauncherPress::Inert,
    }
}

/// F16 T4 (S5): what a keyboard capability report needs from the shell.
/// The repeat source requires the event loop's handle, so an early
/// capability is REMEMBERED (never dropped) and registered once the loop
/// exists (defect 1 of the L8 review). Pure so tests pin the three-way
/// decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyboardCapability {
    /// Nothing to do: no capability, or the keyboard already exists.
    Ignore,
    /// Register the keyboard now (the loop handle exists).
    Register,
    /// Remember the seat and retry once the loop handle exists.
    Remember,
}

fn keyboard_capability_plan(
    has_capability: bool,
    registered: bool,
    loop_ready: bool,
) -> KeyboardCapability {
    if !has_capability || registered {
        KeyboardCapability::Ignore
    } else if loop_ready {
        KeyboardCapability::Register
    } else {
        KeyboardCapability::Remember
    }
}

/// Whether a synthesized repeat still belongs to the key currently held. A
/// repeat is only a repeat while the held snapshot matches: after a close, a
/// focus loss or a capability removal the snapshot is cleared, and a late
/// timer tick must act on nothing.
fn repeat_belongs_to_held_key(held: Option<u32>, event: u32) -> bool {
    held == Some(event)
}

/// F18 T2 (S4): the grab invariant's decision — the password entry's
/// page is visible exactly while the owning frame's popout box still
/// shows the Wi-Fi page AND occupies pixels. Anything else (another
/// popout, a closed or emptied box, no frame at all) is a hidden entry,
/// and the keyboard grab must come down with it.
fn wifi_entry_page_visible(current: Option<&desktop::popout::Popout>, showing: bool) -> bool {
    matches!(current, Some(desktop::popout::Popout::Wifi)) && showing
}

/// F16 T4 (S5): the one output whose launcher owns the shell's single
/// launcher surface. The recorded owner wins while its launcher is still
/// open; a stale record falls back to the first open frame, and every other
/// open launcher is closed by the caller (two Exclusive surfaces must never
/// fight over the keyboard).
fn arbitrate_launcher_owner(recorded: Option<usize>, open: &[usize]) -> Option<usize> {
    recorded
        .filter(|index| open.contains(index))
        .or_else(|| open.first().copied())
}

/// Whether a queued [`desktop::wallpaper::WallpaperEvent::ThemeApplied`]
/// still owns the theme intent: a manual theme change or a newer pick bumps
/// the shared generation. A watched file is not a reason to suppress the
/// already-evaluated config: its watcher may miss a same-content or
/// retargeted write, and a duplicate reload of the same content is harmless.
fn theme_applied_action(generation: u64, current: u64) -> bool {
    generation == current
}

/// The launcher owner after frame `removed` leaves the list: a removed owner
/// releases the record, a later owner shifts down with its frame. Pure so the
/// rebase is pinned without Wayland.
fn rebase_launcher_owner(owner: Option<usize>, removed: usize) -> Option<usize> {
    match owner {
        Some(index) if index == removed => None,
        Some(index) if index > removed => Some(index - 1),
        other => other,
    }
}

/// F15 T5: the model events the drawer bridge rides. The drawers'
/// measured boxes re-measure from the bar model on every strip draw
/// (since T7 the real panels measure — the controls page's level rows
/// and the notification corner's center model) and the motion timings
/// ride the config, so those model
/// changes must re-drive the bridge even with the pointer idle and the
/// animation timer dropped. Audio is deliberately absent: a snapshot
/// that moves the controls height re-measures in the ordinary draw it
/// already drives — the height re-plans at that next driven instant,
/// and no drawer event exists for audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrawerModelEvent {
    /// A notification landed with a moved unseen count: the bell badge
    /// repaints and an open notifications drawer re-measures. An entry
    /// the open center saw (count unchanged) routes nothing.
    Notifications { count_changed: bool },
    /// A config reload: `DesktopFrame::reload` re-adopted the motion
    /// timings and the fresh knobs may have moved the boxes under a
    /// live drawer. A live profile switch (on or off) rides this too.
    Reload,
    /// A Niri model event (workspace/focus tail): the fresh model
    /// re-measures at the drive; an idle bridge costs nothing.
    Focus,
}

/// F17 T14 (S19): the model's toast rows — the daemon's visible set in
/// the panel's card terms, but only under a desktop frame set with the
/// `[notifications]` gate on. The pure toast gate, decided here so
/// tests pin it: the classic bar path sees an empty stack (its banner
/// stays), and a disabled gate hides toasts live (the settings toggle).
fn toast_model_rows(
    desktop_frames: usize,
    notifications_enabled: bool,
    toasts: &[notifications::Notification],
) -> Vec<render::controls::ToastRow> {
    if desktop_frames == 0 || !notifications_enabled {
        return Vec::new();
    }
    toasts.iter().map(render::controls::ToastRow::of).collect()
}

/// F15 T5: whether a model event owes the drawer bridge — the routing
/// rule, decided here so tests pin it: a live desktop frame set is
/// required (the horizontal bar path routes nothing and stays
/// untouched), and the event must be one the drawers ride. The drive
/// itself is idle-safe: an identical plan re-plans nothing, strips that
/// did not re-plan draw nothing, and the pace timer arms only while
/// some frame owes a wakeup — model events never idle-wake.
fn model_event_drawer_drive(frames: usize, event: DrawerModelEvent) -> bool {
    frames > 0
        && match event {
            DrawerModelEvent::Notifications { count_changed } => count_changed,
            DrawerModelEvent::Reload | DrawerModelEvent::Focus => true,
        }
}

#[derive(Clone, Deserialize)]
struct NiriWorkspace {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    idx: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    output: String,
    #[serde(default, rename = "is_focused")]
    focused: bool,
    /// Per-output active workspace (niri's `is_focused` is GLOBAL — only
    /// the focused output's workspace carries it — while `is_active` marks
    /// each output's own active workspace; everything per-bar reads this).
    #[serde(default, rename = "is_active")]
    active: bool,
    #[serde(default)]
    active_window_id: Option<u64>,
    /// Any window on the workspace requests attention (F7 S1).
    #[serde(default, rename = "is_urgent")]
    urgent: bool,
}

/// Maps typed workspaces to the bar's render model, sorted by idx (niri
/// reports creation order; the bar shows them by index like the quickshell
/// config did). Pure so tests pin the ordering and the field mapping.
/// F7 S1: patch one workspace's urgency in place (pure so tests pin it).
fn patch_workspace_urgency(workspaces: &mut [NiriWorkspace], id: u64, urgent: bool) {
    for ws in workspaces.iter_mut() {
        if ws.id == id {
            ws.urgent = urgent;
            break;
        }
    }
}

/// F7 S3: one place sets the global focused app + its window title (the
/// app-island hover swap reads the title; the icon resolves from app_id).
fn set_focused_app(state: &mut Shell, app: Option<String>, title: Option<String>) {
    state.focused_app = app.unwrap_or_default();
    state.focused_app_title = title.unwrap_or_default();
}

/// F7 S3: icon size (px) resolved for the focused-app chip.
const FOCUSED_APP_ICON_SIZE: u32 = 18;

fn workspace_chips_model(list: Vec<niri::Workspace>) -> Vec<NiriWorkspace> {
    let mut chips: Vec<NiriWorkspace> = list
        .into_iter()
        .map(|ws| NiriWorkspace {
            id: ws.id,
            idx: u32::try_from(ws.idx).unwrap_or(0),
            name: ws.name,
            output: ws.output,
            focused: ws.is_focused,
            active: ws.is_active,
            active_window_id: ws.active_window_id,
            urgent: ws.is_urgent,
        })
        .collect();
    chips.sort_by_key(|ws| ws.idx);
    chips
}

/// F7 S2 hit-test: click x inside the workspaces island → the chip's
/// ordinal. Paddings and between-chip gaps are dead zones.
fn ws_chip_index_at(
    click_x: f32,
    pill_x: f32,
    chip_width: f32,
    chip_gap: f32,
    padding: f32,
    count: usize,
) -> Option<usize> {
    let local = click_x - pill_x - padding;
    if local < 0.0 {
        return None;
    }
    let stride = chip_width + chip_gap;
    let index = (local / stride) as usize;
    if index >= count || local - index as f32 * stride >= chip_width {
        return None;
    }
    Some(index)
}

/// The JSON-IPC request focusing a workspace by its stable niri id —
/// positional-free: the id addresses the workspace on its own output
/// wherever focus currently sits. Wire shape confirmed on the running
/// niri (26.04): `FocusWorkspace` by reference `Id` — the parent's live
/// round trip was answered `{"Ok":"Handled"}` and workspace 2 took
/// focus.
fn niri_focus_workspace_by_id_request(id: u64) -> serde_json::Value {
    serde_json::json!({ "Action": { "FocusWorkspace": { "reference": { "Id": id } } } })
}

/// The JSON-IPC request focusing a workspace by its 1-based index on
/// the focused output (the placeholder's second command). The CLI's
/// `focus-workspace <REFERENCE>` takes an index — its `--by-id` flag is
/// rejected by the installed niri — and the IPC expresses that as the
/// `Index` reference of the same `FocusWorkspace` action.
fn niri_focus_workspace_by_index_request(number: u32) -> serde_json::Value {
    serde_json::json!({ "Action": { "FocusWorkspace": { "reference": { "Index": number } } } })
}

/// The JSON-IPC request moving the keyboard to one output by name (the
/// placeholder's first command). niri 26.04 has NO focus-output action
/// (the CLI names it unrecognized); the supported action is
/// `FocusMonitor`, taking the output's name.
fn niri_focus_output_request(output: &str) -> serde_json::Value {
    serde_json::json!({ "Action": { "FocusMonitor": { "output": output } } })
}

/// One niri JSON-IPC round trip on the socket at `path`: connect, send
/// the request line, half-close the write side (the confirmed protocol
/// — the server answers once the request is complete), then read one
/// reply line. `true` only when the reply reports `Ok` (niri answers
/// `{"Ok":"Handled"}` for actions); an `Err` reply, an empty stream or
/// any transport failure is `false`.
fn niri_send(path: &str, request: &serde_json::Value) -> bool {
    let Some(mut stream) = niri_connect_bounded(path) else {
        return false;
    };
    if stream.set_read_timeout(Some(NIRI_IPC_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(NIRI_IPC_TIMEOUT)).is_err()
    {
        return false;
    }
    // One JSON line — exactly the bytes the `niri msg` client sends.
    let mut line = request.to_string();
    line.push('\n');
    if stream.write_all(line.as_bytes()).is_err() {
        return false;
    }
    // Half-close the write side (the confirmed protocol): the server
    // answers once the request is complete; the reply direction stays.
    let _ = stream.shutdown(Shutdown::Write);
    let mut reply = String::new();
    if BufReader::new(&mut stream).read_line(&mut reply).is_err() {
        return false;
    }
    match serde_json::from_str::<serde_json::Value>(&reply) {
        Ok(value) => value.get("Ok").is_some(),
        Err(_) => false,
    }
}

/// Bound on every niri-IPC op: the connect wait, the write and the
/// read each get at most this long, and every `niri_send` call runs on
/// an off-loop thread — a wedged compositor can never stall the UI.
const NIRI_IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// R3-2: bounded nonblocking connect — the one implementation lives in
/// `niri` next to the rest of the socket IPC (F17 T20); same bounds, same
/// posture.
fn niri_connect_bounded(path: &str) -> Option<UnixStream> {
    niri::connect_bounded(path)
}

/// The placeholder pairing over one socket path: focus the output
/// first, then — only after that round trip reported `Ok` — focus the
/// workspace number. The second command can never race (or follow a
/// failed) first. Returns whether both landed.
fn niri_placeholder_pairing(path: &str, output: &str, number: u32) -> bool {
    if !niri_send(path, &niri_focus_output_request(output)) {
        return false;
    }
    niri_send(path, &niri_focus_workspace_by_index_request(number))
}

/// The niri socket path this shell talks to (`NIRI_SOCKET`, exactly the
/// variable the `niri` tools themselves honor). `None` when unset — the
/// one definition lives in `niri` (F17 T20).
fn niri_socket_path() -> Option<String> {
    niri::socket_path()
}

/// One click's focus command through the ACTIVE backend: `SWAYSOCK` set
/// means sway (positional-free `workspace number N`, quoted names, the
/// placeholder pad as one `;` pairing), otherwise the niri JSON-IPC wire
/// exactly as before (F17 T1). Re-reads the environment per command so
/// tests drive the decision; the FIFO worker stays the single
/// serialization point for both backends.
fn backend_focus(focus: &RailWorkspaceFocus) -> bool {
    if let Some(path) = sway::socket_path() {
        return match focus {
            RailWorkspaceFocus::ById { id } => sway::focus_workspace_by_id(&path, *id),
            RailWorkspaceFocus::Placeholder { output, number } => {
                sway::focus_placeholder(&path, output, *number)
            }
        };
    }
    let Some(path) = niri_socket_path() else { return false };
    match focus {
        RailWorkspaceFocus::ById { id } => niri_send(&path, &niri_focus_workspace_by_id_request(*id)),
        RailWorkspaceFocus::Placeholder { output, number } => {
            niri_placeholder_pairing(&path, output, *number)
        }
    }
}

/// R3-2: ONE FIFO worker serializes all focus actions (never a thread
/// per click): a later click's command runs only after the earlier
/// click's finished; try_send never blocks and drops on full/closed queues.
fn enqueue_workspace_focus(focus: RailWorkspaceFocus) {
    static QUEUE: std::sync::OnceLock<std::sync::mpsc::SyncSender<RailWorkspaceFocus>> = std::sync::OnceLock::new();
    let sender = QUEUE.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(8); // bounded FIFO
        let _ = std::thread::Builder::new().name("niri-focus".into()).spawn(move || {
            for focus in receiver {
                if !backend_focus(&focus) { eprintln!("oh-shell: workspace focus failed: {focus:?}"); }
            }
        });
        sender
    });
    if sender.try_send(focus).is_err() {
        eprintln!("oh-shell: focus queue full or worker gone; click dropped");
    }
}

/// The workspace one rail slot click focuses. Real workspaces carry
/// their stable niri id (a positional-free command — no focus-output
/// pairing, no inter-process race); a padded placeholder slot has no id,
/// so it falls back to the output-paired index commands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RailWorkspaceFocus {
    ById { id: u64 },
    Placeholder { output: String, number: u32 },
}

/// F15 T4: the workspace a rail slot click focuses. The slot resolves
/// against the frame's output's CURRENT workspace list — re-filtered at
/// press time, never a draw-time snapshot (the model may have changed
/// under the pointer; a stale index must not switch a stale workspace).
/// Past the list's end the slot is one of the configured placeholder
/// pads: its own workspace number. `None` on a nameless frame — with no
/// output to target there is nothing to switch.
fn rail_workspace_focus(
    output: Option<&str>,
    workspaces: &[NiriWorkspace],
    index: usize,
) -> Option<RailWorkspaceFocus> {
    let output = output?;
    let local: Vec<&NiriWorkspace> =
        workspaces.iter().filter(|ws| ws.output == output).collect();
    Some(match local.get(index) {
        Some(ws) => RailWorkspaceFocus::ById { id: ws.id },
        None => RailWorkspaceFocus::Placeholder {
            output: output.to_string(),
            number: (index + 1) as u32,
        },
    })
}

/// R3-1: the workspace one horizontal chip click focuses — its
/// output's nth real stable id; NOTHING on a nameless bar (restored
/// unknown-output guard), never a placeholder.
fn horizontal_workspace_focus(
    output: Option<&str>,
    workspaces: &[NiriWorkspace],
    index: usize,
) -> Option<u64> {
    match rail_workspace_focus(output, workspaces, index) {
        Some(RailWorkspaceFocus::ById { id }) => Some(id),
        _ => None,
    }
}

/// F15 T4: the media command one rail media press means. The payload is
/// the exact player the drawn column rendered — identity and owner travel
/// verbatim (the audio panel's never-retarget rule). PAUSE-ONLY: a rail
/// press stops playback (CanPause); resume belongs to T6's dashboard
/// media tab, so a paused player's press is inert.
fn rail_media_command(
    identity: &str,
    owner: &str,
    status: media::PlaybackStatus,
    can_pause: bool,
) -> Option<media::MediaCommand> {
    // Pause-only: a playing player with CanPause stops. Resuming is T6's
    // dashboard media tab, so a paused player's press is inert — as are
    // unknown statuses and missing capabilities (a dimmed button).
    if status != media::PlaybackStatus::Playing || !can_pause {
        return None;
    }
    Some(media::MediaCommand::Pause {
        identity: identity.to_string(),
        owner: owner.to_string(),
    })
}

/// F15 T6: what one dashboard page press means. `slot` is the resolved
/// press site (`None` = page pixels outside every routable region),
/// `model` the per-output model the published page was painted from,
/// `current_tab` the frame's shown tab. Pure so tests pin the routing:
/// a tab switch only when the tab really changes (a same-tab press
/// repaints nothing), a transport press binds the EXACT player the card
/// rendered — identity + owner verbatim, capability-gated by that
/// player's own state, never retargeted to another player — and the
/// slider press starts a seek drag bound to the exact drawn player
/// (CanSeek, length and track id gating it). This is where the rail's
/// pause-only contract completes: the
/// rail press only ever pauses; a PAUSED player resumes here (CanPlay).
fn dash_press_decision(
    slot: Option<desktop::window::DashSlot>,
    model: &render::BarModel,
    current_tab: render::dashboard::DashTab,
) -> DashPress {
    let Some(slot) = slot else {
        return DashPress::Outside;
    };
    match slot {
        desktop::window::DashSlot::Slider { value, identity, owner } => {
            // The slider binds the player the groove was drawn for, by
            // identity + owner (never a retarget); a dead player or a
            // missing CanSeek/length/track id is inert.
            match model
                .media
                .iter()
                .find(|player| player.identity == identity && player.owner == owner)
            {
                Some(player) => match render::dashboard::seek_command(player, value) {
                    Some(_) => DashPress::Seek { identity, owner, fraction: value },
                    None => DashPress::Inert,
                },
                None => DashPress::Inert,
            }
        }
        desktop::window::DashSlot::Target(render::dashboard::DashTarget::Tab(tab)) => {
            if tab == current_tab {
                DashPress::Inert
            } else {
                DashPress::SwitchTab(tab)
            }
        }
        desktop::window::DashSlot::Target(target) => {
            let (button, identity, owner) = match &target {
                render::dashboard::DashTarget::Previous { identity, owner } => {
                    (render::dashboard::DashButton::Previous, identity, owner)
                }
                render::dashboard::DashTarget::PlayPause { identity, owner } => {
                    (render::dashboard::DashButton::PlayPause, identity, owner)
                }
                render::dashboard::DashTarget::Next { identity, owner } => {
                    (render::dashboard::DashButton::Next, identity, owner)
                }
                render::dashboard::DashTarget::Tab(_) => unreachable!("tabs decided above"),
            };
            // The exact player the card rendered, by identity + owner;
            // gone between draw and press = inert, never a retarget.
            let Some(player) = model
                .media
                .iter()
                .find(|player| player.identity == *identity && player.owner == *owner)
            else {
                return DashPress::Inert;
            };
            match render::dashboard::transport_press(player, button) {
                Some(command) => DashPress::Command(command),
                None => DashPress::Inert,
            }
        }
    }
}

/// F15 T6: the action one dashboard press resolves to (see
/// [`dash_press_decision`]).
#[derive(Clone, Debug, PartialEq)]
enum DashPress {
    /// Switch the drawer's page: that output's frame repaints once.
    SwitchTab(render::dashboard::DashTab),
    /// Send this transport command to the exact drawn player.
    Command(media::MediaCommand),
    /// Start a seek drag on the exact drawn player: the fraction updates
    /// with the pointer and the release commits it.
    Seek { identity: String, owner: String, fraction: f32 },
    /// Consumed inside the page but nothing to do: a same-tab press, a
    /// missing capability, a dead player, or a slider without a seek.
    Inert,
    /// Page pixels outside every routable region.
    Outside,
}

/// F15 T7: the action one controls-page press resolves to (see
/// [`panel_press_decision`]).
#[derive(Clone, Debug, PartialEq)]
enum PanelPress {
    /// Send this audio command through the audio backend — a level's
    /// SetVolume or an icon's ToggleMute.
    Audio(audio::AudioCommand),
    /// Mirror do-not-disturb to this state through the daemon path.
    Dnd(bool),
    /// Clear the center's history (the F9 footer's path).
    Clear,
    /// Dismiss the center row at this index (the F9 center's exact
    /// dismiss-by-index path).
    DismissNote(usize),
    /// Store this brightness percent through the gamma rig's path.
    Brightness(f32),
    /// Run this session action through `run_power_action`'s arm.
    Session(render::controls::SessionCommand),
    /// Consumed inside the page but nothing to route: a stale mic's
    /// mute, an unavailable device's level, a lock/hibernate press (no
    /// existing command path), a center that closed between draw and
    /// press.
    Inert,
    /// Page pixels outside every routable region.
    Outside,
}

/// F15 T7: what one controls-page press means. `slot` is the resolved
/// press site (`None` = page pixels outside every routable region),
/// `model` the per-output model read fresh at press time (the
/// dashboard's rule: no snapshot binding, the current truth gates).
/// The press contract is `render::controls`' own, verbatim: a level
/// press means SetVolume only for an available device (the F10 panel's
/// drag-commit rule — an unavailable device never retries), an icon
/// press means ToggleMute through the F10 mute rows' exact gating (an
/// unavailable device and a stale mic never retry — R1-1), the switch
/// flips the daemon's DND, a note press dismisses by index, Clear
/// empties the history, and session actions map onto
/// `run_power_action`'s existing arms — Lock and Hibernate have no
/// existing path, so they stay inert, never a new command path. Pure so
/// tests pin the routing.
fn panel_press_decision(
    slot: Option<desktop::window::PanelSlot>,
    model: &render::BarModel,
) -> PanelPress {
    let Some(slot) = slot else {
        return PanelPress::Outside;
    };
    let center = model.notif_center.as_ref();
    match slot {
        desktop::window::PanelSlot::Slider(kind, fraction) => match kind {
            render::controls::SliderKind::Volume => {
                match render::controls::volume_press(
                    model.audio.output.available,
                    fraction,
                    audio::Device::Output,
                ) {
                    Some(command) => PanelPress::Audio(command),
                    None => PanelPress::Inert,
                }
            }
            render::controls::SliderKind::Mic => {
                match render::controls::volume_press(
                    model.audio.mic.available,
                    fraction,
                    audio::Device::Mic,
                ) {
                    Some(command) => PanelPress::Audio(command),
                    None => PanelPress::Inert,
                }
            }
            render::controls::SliderKind::Brightness => {
                PanelPress::Brightness(render::controls::brightness_press(fraction))
            }
        },
        desktop::window::PanelSlot::Item(target) => match target {
            render::controls::ControlTarget::Mute { device } => {
                let (state, stale) = match device {
                    // The output is never marked stale (R1-1 is about
                    // the mic's privacy; a stale volume is harmless).
                    audio::Device::Output => (&model.audio.output, false),
                    audio::Device::Mic => (&model.audio.mic, model.audio_mic_stale),
                };
                match render::controls::mute_press(state, stale, device) {
                    Some(command) => PanelPress::Audio(command),
                    None => PanelPress::Inert,
                }
            }
            render::controls::ControlTarget::Dnd => match center {
                // The drawn switch means its flipped state, through the
                // render module's own press API; a center that closed
                // between draw and press routes nothing.
                Some(center) => match render::controls::dnd_press(center.dnd) {
                    notifications::Command::SetDnd(on) => PanelPress::Dnd(on),
                    _ => PanelPress::Inert,
                },
                None => PanelPress::Inert,
            },
            render::controls::ControlTarget::Clear => {
                // The F9 footer exists only while there is something to
                // clear; a center without rows routes nothing.
                if center.is_some_and(|center| !center.rows.is_empty()) {
                    PanelPress::Clear
                } else {
                    PanelPress::Inert
                }
            }
            render::controls::ControlTarget::Note { index } => {
                // The F9 center's dismiss-by-index path, over the rows
                // the drawn page rendered.
                if center.is_some() {
                    PanelPress::DismissNote(index)
                } else {
                    PanelPress::Inert
                }
            }
            render::controls::ControlTarget::Session(action) => {
                match render::controls::session_command(action) {
                    Some(command) => PanelPress::Session(command),
                    // Lock and Hibernate: no existing command path, the
                    // press stays inert (the module docs).
                    None => PanelPress::Inert,
                }
            }
        },
    }
}

/// F15 T4: the mute command one rail speaker/mic press sends, if any —
/// the panel's mute-row gating, verbatim: an unavailable device and a
/// stale mic never retry (R1-1: a stale mic state must not be backed
/// blindly). Returns `None` on a non-actionable device.
fn rail_mute_request(
    state: &audio::AudioState,
    mic_stale: bool,
    device: audio::Device,
) -> Option<audio::AudioCommand> {
    let row = match device {
        audio::Device::Output => render::mute_row_display(
            state.output.available,
            state.output.muted,
            false,
        ),
        audio::Device::Mic => render::mute_row_display(
            state.mic.available,
            state.mic.muted,
            mic_stale,
        ),
    };
    row.enabled.then_some(audio::AudioCommand::ToggleMute(device))
}

/// F15 T4: the activation one rail tray-chip press sends — the SNI item
/// matching the drawn chip's key, verbatim; `None` (inert) when the item
/// is gone.
fn rail_tray_request(items: &[tray::TrayItem], key: &str) -> Option<ActivateRequest> {
    items
        .iter()
        .find(|item| item.key == key)
        .map(|item| ActivateRequest {
            service: item.service.clone(),
            path: item.path.clone(),
        })
}

/// F7 bugfix: a workspace became its output's active one. Marks the
/// workspace active and demotes its same-output siblings — without this
/// the auto-hide rule kept reading the PREVIOUS workspace's active flags
/// (stale full-width tile) after every switch. Pure so tests pin it.
fn apply_workspace_activated(workspaces: &mut [NiriWorkspace], id: u64, focused: bool) {
    let output = workspaces
        .iter()
        .find(|ws| ws.id == id)
        .map(|ws| ws.output.clone());
    let Some(output) = output else { return };
    for ws in workspaces.iter_mut() {
        if ws.id == id {
            ws.active = focused;
        } else if focused && ws.output == output {
            ws.active = false;
        }
    }
}

/// F9 S1: Spanish relative time for a history entry.
fn relative_time(at: Instant, now: Instant) -> String {
    let secs = now.saturating_duration_since(at).as_secs();
    match secs {
        0..=59 => "ahora".to_string(),
        60..=3599 => format!("hace {} min", secs / 60),
        3600..=86_399 => format!("hace {} h", secs / 3600),
        _ => format!("hace {} d", secs / 86_400),
    }
}

/// F8 S1: byte size of the bar-canvas shm pool (both dimensions in
/// buffer pixels; SCT pools are grow-only, so this is the shrink target
/// after any taller surface closes).
fn bar_canvas_pool_bytes(width: u32, scale: u32, height: u32, slots: u32) -> usize {
    (width * scale * height * scale * 4 * slots) as usize
}

/// F6 auto-hide rule: the bar hides when its output's focused window's
/// tile spans ≥95% of the workspace view width (gaps eat a few pixels).
fn auto_hide_wanted(tile_width: Option<f64>, workspace_width: f64) -> bool {
    match tile_width {
        Some(w) => workspace_width > 0.0 && w >= workspace_width * 0.95,
        None => false,
    }
}

/// Height of the reveal strip a hidden bar collapses to (F6 S3).
const AUTO_HIDE_STRIP_PX: u32 = 4;

/// The surface target (height, exclusive zone) ONE bar must carry given
/// the shell's current mode. Single source of truth for every geometry
/// path — open, close, auto-hide and reload — so a height-changing
/// reload can never grow a bar that its surface's close would not
/// restore (verifier final block): the grown canvas belongs only to the
/// bar hosting an open surface; every other bar keeps its normal height.
fn bar_target(
    settings_open: bool,
    settings_host: bool,
    popup_open: bool,
    popup_host: bool,
    audio_open: bool,
    audio_host: bool,
    auto_hidden: bool,
    output_bars: usize,
    bar_height: u32,
) -> (u32, i32) {
    let height = if settings_open && settings_host {
        render::settings_surface_height(output_bars)
    } else if popup_open && popup_host {
        render::BAR_HEIGHT_POPUP
    } else if audio_open && audio_host {
        render::audio_panel_surface_height(bar_height)
    } else if auto_hidden {
        AUTO_HIDE_STRIP_PX
    } else {
        bar_height
    };
    let exclusive = if auto_hidden { 0 } else { bar_height as i32 };
    (height, exclusive)
}

/// The bar geometry we last REQUESTED via commit (R3-2). `BarState::height`
/// only moves when the compositor delivers its configure, so after an
/// open's enlargement commit — and before that configure arrives — the
/// configured height still shows the old size while the request is
/// outstanding: a close deciding against it would skip the restoring
/// commit and strand the request. Commit decisions therefore compare
/// against what we last requested. The zone sits on the same tracker
/// (the compositor never reports it back at all).
#[derive(Clone, Copy, Debug)]
struct RequestedGeometry {
    height: u32,
    exclusive: i32,
}

impl RequestedGeometry {
    fn new(height: u32, exclusive: i32) -> Self {
        Self { height, exclusive }
    }

    /// Records a commit that sizes the surface only (the panel opens
    /// never touch the zone request).
    fn record_height(&mut self, height: u32) {
        self.height = height;
    }

    /// Records both halves (the shared sync path re-arms the zone).
    fn record(&mut self, height: u32, exclusive: i32) {
        self.height = height;
        self.exclusive = exclusive;
    }

    /// One atomic height-AND-zone decision: either half off target means
    /// a request is still outstanding.
    fn needs_commit(&self, target: (u32, i32)) -> bool {
        self.height != target.0 || self.exclusive != target.1
    }
}


/// Focused app for ONE output: that output's focused workspace's active
/// window, resolved through the windows map (F5 T4). `None` = the output
/// shows no focused app right now (its focused workspace is empty).
/// Returns the raw app_id + the window's full title (F7 S3).
fn focused_app_for_output(
    workspaces: &[NiriWorkspace],
    windows: &std::collections::HashMap<u64, niri::Window>,
    output_name: &str,
) -> Option<(String, Option<String>)> {
    // The output's OWN active workspace (niri's is_focused is global).
    let ws = workspaces
        .iter()
        .find(|ws| ws.output == output_name && ws.active)?;
    let id = ws.active_window_id?;
    let win = windows.get(&id)?;
    // A leaf with no app_id (a Wayland client that never set one, some
    // XWayland cases) is still a real window: the title stands in as the
    // app identity so the rail shows it instead of "Desktop" (L8 S2 #1);
    // the icon lookup then falls back to the desktop glyph.
    let app_id = win.app_id.clone().or_else(|| win.title.clone())?;
    Some((app_id, win.title.clone()))
}

/// The rare recovery valve when a focus event names an unknown window
/// (the stream normally delivers WindowOpenedOrUpdated first). Backend
/// selected: sway runs GET_WORKSPACES + GET_TREE on a WORKER with an
/// overall deadline (F17 verifier #1 — a wedged compositor must never
/// stall focus recovery); niri mirrors that posture over its socket
/// (F17 T20: worker + deadline, synthesized typed events through the ONE
/// event path — no `niri msg` subprocess queries); a failure degrades to
/// one log line and the current model stands.
fn snapshot_for_focus_recovery(state: &mut Shell) {
    const RECOVERY_DEADLINE: Duration = Duration::from_secs(2);
    if let Some(path) = sway::socket_path() {
        match sway::snapshot_events_bounded(&path, RECOVERY_DEADLINE) {
            Ok(events) => {
                for event in events {
                    apply_niri_event(state, event);
                }
                state.dirty_all();
                if !state.any_frame_pending() {
                    state.draw();
                }
            }
            Err(e) => {
                eprintln!(
                    "oh-shell: sway snapshot for focus recovery failed ({e}); keeping the current model"
                );
            }
        }
        return;
    }
    if let Some(path) = niri_socket_path() {
        match niri::snapshot_events_bounded(&path, RECOVERY_DEADLINE) {
            Ok(events) => {
                for event in events {
                    apply_niri_event(state, event);
                }
                state.dirty_all();
                if !state.any_frame_pending() {
                    state.draw();
                }
            }
            Err(e) => {
                eprintln!(
                    "oh-shell: niri snapshot for focus recovery failed ({e}); keeping the current model"
                );
            }
        }
    }
}

/// One-time startup snapshot: workspaces + windows are queried over the
/// niri socket once (F17 T20: no `niri msg` child, the queries run on a
/// bounded off-loop worker with an overall deadline), then the typed
/// event stream keeps state current with no query. The success path
/// keeps the exact mutations the subprocess version had; a failure —
/// unset socket (already logged at stream spawn), dead socket, deadline
/// — degrades to one log line and an empty model, never an exit.
fn snapshot_niri_state(state: &mut Shell) {
    let Some(path) = niri_socket_path() else {
        return; // spawn_event_stream already logged the unset socket
    };
    match niri::snapshot_state_bounded(&path, NIRI_IPC_TIMEOUT) {
        Ok((workspaces, windows)) => {
            state.workspaces = workspace_chips_model(workspaces);
            state.windows = windows.into_iter().map(|win| (win.id, win)).collect();
            // Startup authority: the window niri marks focused.
            state.last_focus = state
                .windows
                .iter()
                .find(|(_, win)| win.is_focused)
                .map(|(id, _)| *id);
            let focused = state.last_focus.and_then(|id| state.windows.get(&id));
            let app = focused.and_then(|win| win.app_id.clone());
            let title = focused.and_then(|win| win.title.clone());
            set_focused_app(state, app, title);
        }
        Err(e) => {
            eprintln!(
                "oh-shell: niri startup snapshot failed ({e}); the bar keeps running without workspace updates"
            );
        }
    }
    state.dirty_all();
    if !state.any_frame_pending() {
        state.draw();
    }
}

/// Applies one typed niri event to the bar state: no subprocess, no
/// re-query — each event carries everything needed (F5 S1). Events the bar
/// does not render yet (urgency chips, layouts, hotplug) are ignored here
/// and wired by later tasks.
fn apply_niri_event(state: &mut Shell, event: niri::NiriEvent) {
    match event {
        niri::NiriEvent::WorkspacesChanged(list) => {
            state.workspaces = workspace_chips_model(list);
        }
        niri::NiriEvent::WindowsChanged(windows) => {
            state.windows = windows.into_iter().map(|win| (win.id, win)).collect();
            let focused = state.last_focus.and_then(|id| state.windows.get(&id));
            let app = focused.and_then(|win| win.app_id.clone());
            let title = focused.and_then(|win| win.title.clone());
            set_focused_app(state, app, title);
        }
        niri::NiriEvent::WindowOpenedOrChanged(win) => {
            let focused_update = state.last_focus == Some(win.id);
            if focused_update {
                set_focused_app(state, win.app_id.clone(), win.title.clone());
            }
            state.windows.insert(win.id, win);
        }
        niri::NiriEvent::WindowClosed { id } => {
            state.windows.remove(&id);
            if state.last_focus == Some(id) {
                // The focused window is gone: clear the island (never keep
                // stale text) and close the popout/menu, like a focus change.
                set_focused_app(state, None, None);
                if state.popup_open {
                    state.set_popup_open(false);
                }
                state.close_menu();
                state.last_focus = None;
            }
        }
        niri::NiriEvent::WindowLayoutsChanged(changes) => {
            // Tile resizes carry no window object: patch the layout in place.
            // Unknown ids skip — a WindowOpenedOrChanged brings the window.
            for (id, layout) in changes {
                if let Some(win) = state.windows.get_mut(&id) {
                    win.layout = Some(layout);
                }
            }
        }
        niri::NiriEvent::WorkspaceActiveWindowChanged { workspace_id, active_window_id } => {
            // Same-workspace focus switches update only the workspace's
            // active window — the focused-app island and the auto-hide rule
            // both read it.
            for ws in state.workspaces.iter_mut() {
                if ws.id == workspace_id {
                    ws.active_window_id = active_window_id;
                    break;
                }
            }
        }
        niri::NiriEvent::WindowFocusChanged(id) => {
            apply_focus_change(state, id);
            return; // the focus path owns its own draw
        }
        niri::NiriEvent::WorkspaceActivated { id, focused } => {
            // F7 bugfix: the per-output active flags feed the auto-hide
            // rule — a switch must re-run it (the generic tail below).
            apply_workspace_activated(&mut state.workspaces, id, focused);
        }
        niri::NiriEvent::WorkspaceUrgencyChanged { id, urgent } => {
            // F7 S1: only the workspace's urgency changes — the dot is
            // rendered on the frame dirty_all() schedules below.
            patch_workspace_urgency(&mut state.workspaces, id, urgent);
        }
        niri::NiriEvent::KeyboardLayoutsChanged(_)
        | niri::NiriEvent::FocusedOutputChanged(_)
        | niri::NiriEvent::OutputsChanged(_) => {}
    }
    // Auto-hide is driven by the same typed events as everything else; a
    // transition re-negotiates the surface (the configure callback draws).
    let count = state.bars.len();
    for idx in 0..count {
        if state.update_auto_hidden(idx) {
            state.sync_bar_geometry(idx);
        }
    }
    state.dirty_all();
    if !state.any_frame_pending() {
        state.draw();
    }
    // F15 T5: the Niri model tail re-drives the drawer bridge (focus and
    // workspace changes ride it) — the fresh model re-measures the boxes
    // and idle drawers make the drive a no-op that arms no timer.
    if model_event_drawer_drive(state.desktop_frames.len(), DrawerModelEvent::Focus) {
        state.drive_desktop_drawers();
    }
}

/// WindowFocusChanged: derives the focused-app island from the windows map.
/// A focus event naming a window we have never seen triggers one snapshot
/// as a rare recovery valve — the stream normally delivers
/// WindowOpenedOrUpdated first. `niri` answers null when no window is
/// focused: like the quickshell config, an absent window must CLEAR the
/// island, not keep the previous app name (stale text over the bar).
fn apply_focus_change(state: &mut Shell, id: Option<u64>) {
    let known = match id {
        None => true,
        Some(wid) => state.windows.contains_key(&wid),
    };
    if !known {
        snapshot_for_focus_recovery(state);
        if let Some(wid) = id {
            if !state.windows.contains_key(&wid) {
                return; // still unknown: keep whatever the snapshot derived
            }
        }
    }
    let focused = id.and_then(|wid| state.windows.get(&wid));
    let app = focused.and_then(|win| win.app_id.clone());
    let title = focused.and_then(|win| win.title.clone());
    set_focused_app(state, app, title);
    if id != state.last_focus {
        // Focus change closes the popout and the tray menu
        // (quickshell behavior).
        if state.last_focus.is_some() && state.popup_open {
            state.set_popup_open(false);
        }
        state.close_menu();
        state.last_focus = id;
    }
    state.dirty_all();
    if !state.any_frame_pending() {
        state.draw();
    }
    // F15 T5: the focus tail re-drives the drawer bridge like every
    // Niri model event — idle drawers cost nothing, arm nothing.
    if model_event_drawer_drive(state.desktop_frames.len(), DrawerModelEvent::Focus) {
        state.drive_desktop_drawers();
    }
}

/// "HH:mm" + "lun 25 dic" in local time, matching the quickshell formats.
fn update_clock(state: &mut Shell) {
    let now = Local::now();
    let date_text = format!(
        "{} {} {}",
        DIAS_ABBR[now.weekday().num_days_from_sunday() as usize],
        now.day(),
        MESES_ABBR[now.month() as usize - 1],
    );
    let time_text = now.format("%H:%M").to_string();
    // F17 T19 (S24): a tick whose strings did not move (5 of every 6 at a
    // 10 s cadence) draws nothing — the repaint fires only on the minute
    // boundary the time actually changes at.
    if state.time_text == time_text && state.date_text == date_text {
        return;
    }
    state.time_text = time_text;
    state.date_text = date_text;
    // T10: the tick dirties the clock strip only — no full-frame sweep
    // for a time string.
    state.dirty_clock();
    if !state.any_frame_pending() {
        state.draw();
    }
}

/// Capitalizes the app_id the way the quickshell `prettyApp` does.
fn pretty_app(app: &str) -> String {
    let mut chars = app.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// S10: the app_id → desktop-entry `Name=` map, keyed by each entry id
/// in both its native (`org-foo-App`) and dotted app-id (`org.foo.app`)
/// shapes, lowercased. Pure so tests pin the shapes.
fn app_name_map(entries: &[launcher_catalog::AppEntry]) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for entry in entries {
        map.insert(entry.id.to_lowercase(), entry.name.clone());
        map.insert(entry.id.replace('-', ".").to_lowercase(), entry.name.clone());
    }
    map
}

/// S10: one app id's human name — the desktop entry's `Name=` when the
/// catalog knows the id (either shape, any case), the capitalized app
/// id otherwise. Never the window title: that is the hover popout's
/// line, not the rail's label.
fn human_app_name(
    map: &std::collections::HashMap<String, String>,
    app_id: &str,
) -> String {
    map.get(&app_id.to_lowercase())
        .cloned()
        .unwrap_or_else(|| pretty_app(app_id))
}

/// Power actions, button order: logout, moon, reboot, power (shell.qml).
/// The logout arm is backend-selected (F17 T1/T20): sway gets the i3
/// `exit` command on its own thread (bounded, off the UI loop), niri the
/// socket `Quit` action on its own thread (bounded round trip, no `niri
/// msg` child); with neither socket, one log line and nothing else.
fn run_power_action(i: usize) {
    if i == 0 {
        if let Some(path) = sway::socket_path() {
            std::thread::spawn(move || {
                if !sway::sway_send(&path, "exit") {
                    eprintln!("oh-shell: sway logout failed");
                }
            });
            return;
        }
        if let Some(path) = niri_socket_path() {
            std::thread::spawn(move || {
                if !niri_send(&path, &niri::quit_request()) {
                    eprintln!("oh-shell: niri logout failed");
                }
            });
            return;
        }
        eprintln!("oh-shell: no compositor IPC (SWAYSOCK/NIRI_SOCKET unset); logout dropped");
        return;
    }
    let spawned = match i {
        1 => Command::new("systemctl").arg("suspend").spawn(),
        2 => Command::new("systemctl").arg("reboot").spawn(),
        _ => Command::new("systemctl").arg("poweroff").spawn(),
    };
    if let Err(e) = spawned {
        eprintln!("power action failed: {e}");
    }
}

/// One bar surface: everything that exists per connected output (F5 S2).
/// Data (workspaces, windows, clock, tray) stays global on `Shell` and is
/// filtered per bar at draw time; gestures are serial (one pointer), so
/// hover/drag/popup state stays global, tagged to `active_bar`/`popup_bar`.
struct BarState {
    output: Option<wl_output::WlOutput>,
    output_name: Option<String>,
    layer: LayerSurface,
    pool: SlotPool,
    /// Size to recreate `pool` at on the next draw (panel-close cleanup).
    pending_pool_shrink: Option<usize>,
    width: u32,
    height: u32,
    /// The geometry we last requested via commit — height AND zone, the
    /// one atomic commit decision (verifier final block, R3-2).
    requested: RequestedGeometry,
    /// A draw is owed to the compositor.
    dirty: bool,
    /// A wl_callback frame request is waiting for the compositor's answer.
    frame_pending: bool,
    /// F6 auto-hide: the bar is collapsed to the reveal strip.
    auto_hidden: bool,
    /// Pointer is over the strip/bar: the rule is overridden until leave —
    /// or until `revealed_at` expires (a Leave can be lost mid-resize, so
    /// the reveal must not hold forever on a stale flag).
    revealed: bool,
    revealed_at: Option<Instant>,
    /// Hit-test layout of the frame currently on screen.
    layout: Option<render::BarLayout>,
    /// F15 T10 S5: this bar's pooled scratch canvas for draw_bar_surface.
    scratch: Option<tiny_skia::Pixmap>,
}

/// One notification center history entry (F9): the notification plus
/// its arrival time for the relative "hace N min" column.
#[derive(Clone, Debug)]
struct NotifEntry {
    notification: notifications::Notification,
    at: Instant,
}

/// F17 T12: the dashboard drawer's request latches — the pure decision
/// core of [`Shell::sync_dashboard_state`], extracted so the open/close
/// cycles test without a Wayland connection. The decoded assets
/// themselves (the avatar pixmap, the bongo frames) stay on `Shell`;
/// the machine holds only the latches gating (re)fetching them and
/// answers the actions each sync must perform.
#[derive(Default)]
struct DashboardLatches {
    /// The avatar worker latch: one request per drawer open — a
    /// missing `~/.face` answers None once and the latch holds until
    /// the drawer closes (never a per-frame spawn).
    avatar_requested: bool,
    /// The bongo decode latch: one decode attempt while the frames
    /// are absent (the ~7 KB embedded stream decodes in ~1 ms).
    bongo_decode_attempted: bool,
    /// One-log-per-session: an undecodable bongo asset logs exactly
    /// one line, across every drawer open of the session.
    bongo_decode_logged: bool,
}

impl DashboardLatches {
    /// The drawer closed: mirrors the closed branch of
    /// [`Shell::sync_dashboard_state`] — the per-open request latches
    /// reset for the next open; the session-wide log flag survives
    /// (one line per session).
    fn closed(&mut self) {
        self.avatar_requested = false;
        self.bongo_decode_attempted = false;
    }

    /// The Dashboard tab shows: decide the avatar request. The latch
    /// sets only when the request actually goes out (a missing feed or
    /// HOME keeps the latch open, so a later sync retries).
    fn avatar_request(&mut self, has_avatar: bool, feed_ready: bool, home_ready: bool) -> bool {
        if !has_avatar && !self.avatar_requested && feed_ready && home_ready {
            self.avatar_requested = true;
            return true;
        }
        false
    }

    /// The Dashboard tab shows: decide the bongo decode attempt. The
    /// latch sets when the attempt is decided — production decodes
    /// right after; a failure asks the session's one log line.
    fn bongo_decode(&mut self, enabled: bool, has_frames: bool) -> bool {
        if enabled && !has_frames && !self.bongo_decode_attempted {
            self.bongo_decode_attempted = true;
            return true;
        }
        false
    }

    /// A decode failed: answer whether this session's one line is due.
    fn log_decode_failure(&mut self) -> bool {
        let first = !self.bongo_decode_logged;
        self.bongo_decode_logged = true;
        first
    }
}

struct Shell {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    /// One bar surface per connected output (F5 S2).
    bars: Vec<BarState>,
    /// F15 T4: one framed-desktop strip set per output — replaces the
    /// horizontal bars whenever `desktop.enabled` (the default horizontal
    /// path is untouched otherwise).
    desktop_frames: Vec<desktop::window::DesktopFrame>,
    /// Bar the pointer/gesture currently acts on (gestures are serial).
    active_bar: usize,
    /// Bar a popout or the settings panel was opened on.
    popup_bar: usize,
    /// F6 auto-hide master switch, from `[behavior] auto_hide` (default off).
    auto_hide_enabled: bool,
    /// The compositor closed the last layer surface; the loop should exit.
    exit_requested: bool,

    workspaces: Vec<NiriWorkspace>,
    focused_app: String,
    /// The focused window's full title (F7 S3 hover swap).
    focused_app_title: String,
    /// XDG icon resolver for the focused-app chip (F7 S3); cached lookups.
    resolver: icons::Resolver,
    /// Windows known from the niri event stream, keyed by id; the source
    /// for the focused-app island (F5 S1).
    windows: std::collections::HashMap<u64, niri::Window>,
    time_text: String,
    date_text: String,
    engine: render::TextEngine,
    /// Parsed config + resolved theme used by the draw path.
    bar_config: render::BarConfig,
    /// Bar height of the running config; a reload may change it.
    bar_height: u32,
    /// Path of the watched config file, when live reload is armed.
    config_path: Option<String>,
    /// The path the config was loaded from (OH_SHELL_CONFIG), even when it
    /// could not be watched: the settings panel writes there.
    source_path: Option<String>,
    /// Whether the F3 watcher is armed for the config file.
    config_watched: bool,
    /// Settings panel interaction state (F4 T3); it renders in the bar.
    settings: SettingsPanel,
    /// Quiet-window debounce for config file changes.
    reload: ReloadDebounce,
    /// F17 T19 (S24): the parked reload-debounce source's registration;
    /// `None` while idle (no deadline armed, zero wakeups).
    reload_timer: Option<calloop::RegistrationToken>,
    /// F17 T19 (S24): the parked settings-save debounce's registration;
    /// `None` while idle (no deadline armed, zero wakeups).
    settings_save_timer: Option<calloop::RegistrationToken>,
    scale: u32,
    qh: QueueHandle<Shell>,
    /// Kept so the tray menu surface can be created on demand.
    compositor: Option<CompositorState>,
    layer_shell: Option<LayerShell>,
    /// Output the bar lives on; the menu targets the same one.
    target_output: Option<wl_output::WlOutput>,

    // Pointer + popout state (T9-T11).
    seat_state: SeatState,
    pointer: Option<wl_pointer::WlPointer>,
    /// Last known pointer position in logical surface coords.
    pointer_pos: (f32, f32),
    popup_open: bool,
    brightness: f32,
    slider_drag: bool,
    pressed_button: Option<usize>,
    hover_hora: bool,
    hover_button: Option<usize>,
    /// Last focused window id (niri), for close-on-focus-change.
    last_focus: Option<u64>,
    /// Live SNI tray items, in display order.
    tray_items: Vec<tray::TrayItem>,
    /// Request channel of the tray-activation worker (D-Bus off the loop).
    tray_activator: std::sync::mpsc::Sender<ActivateRequest>,
    /// Command handle of the tray-menu worker (DBusMenu off the loop).
    menu_worker: MenuHandle,
    /// A menu session is active (from right-click until close).
    menu_requested: bool,
    /// Click point the open menu is placed near.
    menu_origin: (f32, f32),
    test_panel_step: u32,
    /// OH_SHELL_TEST_POPOUT self-drive step.
    test_popout_step: u32,
    /// OH_SHELL_TEST_DRAWER self-drive step (F17 T19 memory probe).
    test_drawer_step: u32,
    /// Latest menu layout; `None` until the first fetch answers.
    menu: Option<render::MenuLayout>,
    /// Id of the hovered menu row.
    menu_hover: Option<u32>,
    /// The popup layer surface, created on first use and reused afterwards.
    menu_layer: Option<LayerSurface>,
    menu_pool: Option<SlotPool>,
    /// Size (bytes) of the menu pool, so a bigger menu can grow it.
    menu_pool_size: usize,
    /// Size the menu surface last configured.
    menu_configured: Option<(u32, u32)>,

    // Settings panel surface (F17 T2): the framed desktop has no bar to
    // host the panel, so the gear opens it on its own top-layer sheet.
    settings_layer: Option<LayerSurface>,
    settings_pool: Option<SlotPool>,
    /// Size (bytes) of the settings pool, so a taller panel can grow it.
    settings_pool_size: usize,
    /// Size the settings surface last configured.
    settings_configured: Option<(u32, u32)>,
    /// Whether the sheet is parked (a close unmapped it with the 1x1 +
    /// null-buffer commit, F17 T6 S5): the next open must run the fresh
    /// map cycle instead of a bare resize.
    settings_parked: bool,
    /// The output the sheet's layer surface is bound to (L8 S3 #9): a
    /// different frame's gear rebinds the sheet to its own monitor.
    settings_layer_output: Option<String>,
    /// The desktop frame whose gear opened the panel (redraw + output
    /// anchoring).
    settings_frame_index: Option<usize>,
    /// The Performance tab's sampler (F17 T6 S8): alive while — and only
    /// while — the tab is visible on some frame; dropping it stops the
    /// thread, so a hidden tab adds no idle CPU. F17 T12: the Dashboard
    /// tab keeps it alive too (the resource bars read the same samples).
    stats_sampler: Option<stats::Sampler>,
    /// F17 T12: the weather card's cache + fetch gate. The cache lives
    /// for [`weather::CACHE_TTL`]; the fetch runs on its own one-shot
    /// thread only while a Dashboard tab is visible and the cache is
    /// stale, and never two at a time.
    weather_cache: Option<weather::Snapshot>,
    weather_fetched_at: Option<std::time::Instant>,
    /// The city the current cache was fetched for: a config change
    /// invalidates the cache even inside its TTL.
    weather_city_used: Option<String>,
    weather_inflight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The calloop feed the worker reports to (`None` until the loop is
    /// up; a sync before that just defers to the next draw).
    weather_feed: Option<calloop::channel::Sender<weather::WeatherEvent>>,
    /// The last fetch failure line — logged when it CHANGES, so an
    /// offline machine prints one line per distinct reason, not one per
    /// open.
    weather_last_failure: Option<String>,
    /// F17 T12: the user card's rows — distro and compositor cached at
    /// startup, uptime refreshed on the dashboard tick (one /proc read).
    user_info: render::UserInfo,
    /// F17 T12: the dashboard drawer's request latches (the avatar
    /// worker, the bongo decode, the session-wide decode-failure log).
    latches: DashboardLatches,
    /// F17 T12: the decoded `~/.face` avatar (worker-loaded) and the
    /// bongo cat's frames (decoded from the embedded asset on the first
    /// dashboard open). Both drop when the last dashboard closes.
    avatar: Option<crate::media_panel::SharedArt>,
    avatar_feed: Option<calloop::channel::Sender<Option<tiny_skia::Pixmap>>>,
    bongo_frames: Option<std::sync::Arc<[tiny_skia::Pixmap]>>,
    bongo_frame: usize,
    /// The ~100 ms one-shot pace advancing the bongo frames — armed only
    /// while the Dashboard tab is visible AND media is playing (no idle
    /// timers), dropped at each tick for the tick to re-arm.
    bongo_pace: Option<calloop::RegistrationToken>,
    /// F17 T9 S11: the optional cava process feeding the Media tab's
    /// spectrum crown. Exists exactly while a Media tab is visible AND
    /// its displayed player is playing — hidden, paused or dead, the
    /// handle drops (kill + reap + config delete) and the crown falls
    /// back to the static profile. Never spawns per frame.
    visualizer: Option<spectrum::Visualizer>,
    /// F17 T9 S11: the ~30 fps one-shot pace (the drawer pace's rule) —
    /// armed only while the visualizer runs, dropped the first idle tick.
    visualizer_pace: Option<calloop::RegistrationToken>,
    /// F17 T9 S11: the one-log-per-session flags (absent cava, died
    /// cava) — the degradation contract allows exactly one line each.
    visualizer_logged_absent: bool,
    visualizer_logged_death: bool,
    /// F17 T9 S11: the generation the last painted crown came from — the
    /// pace tick repaints only when cava produced a NEW frame.
    painted_spectrum: u64,

    // Notification banner (only when `[notifications] enabled = true`).
    banner_layer: Option<LayerSurface>,
    banner_pool: Option<SlotPool>,
    /// F15 T10 S5: the banner draw's pooled scratch canvas.
    banner_scratch: Option<tiny_skia::Pixmap>,
    banner: Option<BannerState>,
    /// Configure lifecycle of the banner surface.
    banner_configure: BannerConfigure,
    /// Command channel to the notification D-Bus worker.
    notification_commands: Option<std::sync::mpsc::Sender<notifications::Command>>,
    /// F10: event channel of the audio backend. Registered once for the
    /// whole session; spawns and respawns reuse it, so the module gate
    /// never needs event-loop access. Events arrive generation-tagged.
    audio_events: Sender<(u64, audio::AudioEvent)>,
    /// F10 S5: owning audio command handle; `None` while no slot composes
    /// the audio module — the backend exists exactly while the indicators
    /// do, and live reloads spawn/stop it in place.
    audio_commands: Option<audio::AudioHandle>,
    /// F10 S4: latest audio snapshot feeding the two bar indicators.
    audio_state: audio::AudioState,
    /// F10: generation of the running audio backend. Bumped on every
    /// spawn and stop; snapshots from any other generation are stragglers
    /// of a stopped backend and are dropped unapplied.
    audio_generation: u64,
    /// F18 T1 (S2/S3): the live power state the status pill and the
    /// power panel draw. `None` always means "nothing to show" (no
    /// battery, no profile service) — the pill simply has fewer slots.
    power_battery: Option<power::BatteryState>,
    power_profiles: Option<power::ProfilesState>,
    /// F18 T2 (S4): the live Wi-Fi state the status pill and the Wi-Fi
    /// panel draw. `None` = no NetworkManager or no Wi-Fi adapter — the
    /// pill simply has no Wi-Fi slot (the honest gates).
    wifi: Option<wifi::WifiState>,
    /// The connect attempt's feedback for the open panel (the worker
    /// reports IN_PROGRESS once NM accepted the activation, then the
    /// device's own outcome).
    wifi_attempt: Option<wifi::AttemptState>,
    /// The password entry while it is open: the owning surface (the
    /// keyboard rides ITS layer surface) plus the typed state.
    /// `None` when the panel shows the list. The password lives only
    /// inside the entry until it moves into the D-Bus command.
    wifi_entry: Option<(WifiEntryHost, desktop::wifi::WifiEntry)>,
    /// F18 T2 (S4): the Wi-Fi write worker's command channel.
    wifi_commands: Option<std::sync::mpsc::Sender<wifi::WifiCommand>>,
    /// The strip surface that currently holds the keyboard for the
    /// Wi-Fi password entry (tracked in KeyboardHandler::enter like
    /// the launcher's focus; keys route only through it).
    wifi_focus: Option<wl_surface::WlSurface>,
    /// The held key whose synthesised repeats feed the Wi-Fi entry
    /// (the launcher's own held-key rule).
    wifi_held_key: Option<KeyEvent>,
    /// F18 T3 (S5): the Bluetooth snapshot (None = no icon — no BlueZ
    /// or no adapter; the honest gates).
    bluetooth: Option<bluetooth::BtState>,
    /// The connect/pair attempt's feedback for the open panel (the
    /// worker reports IN_PROGRESS first, then BlueZ's own verdict).
    bluetooth_attempt: Option<bluetooth::AttemptState>,
    /// F18 T3 (S5): the Bluetooth write worker's command channel.
    bluetooth_commands: Option<std::sync::mpsc::Sender<bluetooth::BtCommand>>,
    /// Whether the scan is currently wanted (the panel is open). The
    /// reconcile sends Start/StopScan exactly on transitions, so the
    /// discovery runs only while the panel is open.
    bluetooth_scan_open: bool,
    /// F18 T1 (S3): the profile-switch worker's command channel. The
    /// worker owns the receiving end and connects to the system bus
    /// lazily on the first switch; all D-Bus work stays off the UI
    /// thread.
    power_commands: Option<std::sync::mpsc::Sender<power::PowerCommand>>,
    /// F10: the shared audio panel — open + hosting bar, the UI-local
    /// slider value while a drag is live, the transient write-failure
    /// line, and the mic-stale mark (R1-1).
    audio_panel_open: bool,
    audio_panel_bar: usize,
    /// F18 T5 (S6): the classic bar's open status panel — which page it
    /// hosts and the bar whose grown surface draws it. The panel shares
    /// the audio panel's mechanism (one open panel per shell).
    status_panel_open: Option<render::StatusPanelKind>,
    status_panel_bar: usize,
    /// T2 S3: the volume drag's write state machine — live preview, one
    /// tagged in-flight write, one pending value, the held final until its
    /// post-snapshot settlement, and the rejection latch.
    audio_drag: AudioDrag,
    /// F16 S7: the OSD panel's live drag in flight, if any.
    osd_drag: Option<OsdDrag>,
    /// F16 T3: the popout's live volume drag in flight, if any.
    popout_drag: Option<PopoutDrag>,
    /// F16 S15: the dashboard seek drag in flight, if any.
    dash_seek_drag: Option<DashSeekDrag>,
    /// F16 S14: the one slider gesture in flight (one pointer, so at most
    /// one) and its paced paint timer. Every desktop slider press, motion
    /// and release goes through it; the strip paint waits for the pace.
    slider_gesture: SliderGesture,
    /// The strip the live gesture paints (frame index + edge), so a paced
    /// paint touches exactly that surface.
    slider_edge: Option<(usize, desktop::frame::Edge)>,
    slider_pace: Option<calloop::RegistrationToken>,
    /// F16 T3/S10: the frame index, tray key and `(service, menu path)`
    /// the menu worker is fetching for (the popout's menu, not the
    /// floating popup). The identity pins late answers to the menu that
    /// asked.
    popout_menu_target: Option<(usize, String, String, String)>,
    /// F16 S7: the last desktop pointer position, per surface — the
    /// wheel has no coordinates of its own, so it aims with this.
    desktop_pointer: Option<(wl_surface::WlSurface, (f64, f64))>,
    audio_status: Option<String>,
    audio_mic_stale: bool,
    /// F11 S2: event channel of the media backend, registered once for
    /// the whole session like the audio feed; spawns and respawns (live
    /// reload) reuse it, so the module gate never needs event-loop access.
    media_events: Sender<(u64, media::MediaEvent)>,
    /// F11 S2: the media backend's lifecycle — generation, tracked
    /// players (paused retained for T4) and the owning handle — driven by
    /// the production [`MediaLifecycle`] logic (spawn/stop arms, straggler
    /// gate, reducer).
    media: MediaLifecycle<media::MediaHandle>,
    /// F11 T4: the panel's artwork channel, registered once like the
    /// other backend feeds; the loader itself exists only while the panel
    /// is open.
    artwork_events: Sender<(u64, artwork::ArtworkEvent)>,
    /// F11 T4: the panel's artwork state — loader, requested source and
    /// the loaded image — driven by the production [`ArtworkPanel`]
    /// logic. Cancels on close, on a source change and whenever the
    /// displayed source disappears (L14's consumer contract).
    artwork: ArtworkPanel<artwork::ArtworkLoader>,
    /// F11 T4: the media card the visible frame was drawn with. Presses
    /// target identity + owner from THIS exact rendered state (L6's
    /// no-retargeting contract), never from a recomputed snapshot.
    audio_panel_card: Option<media_panel::MediaCardModel>,
    /// F11 T4 (verification): the media card's transport-failure line —
    /// SEPARATE from the F10 audio write-failure line: media events
    /// (including Seeked) clear only this one, and a media failure must
    /// never be mistaken for an audio one. The panel's single reserved
    /// row shows whichever transport outcome failed most recently.
    media_status: Option<String>,
    /// Notification center history (F9 S1): newest first, capped.
    notif_history: std::collections::VecDeque<NotifEntry>,
    /// Notifications arrived since the center was last open (bell badge).
    notif_unseen: u32,
    /// Do-not-disturb, mirrored to the daemon via Command::SetDnd (F9 S2).
    notif_dnd: bool,
    /// F17 T14 (S19): the toast mirror — the daemon's visible set,
    /// newest first, which the framed desktop's corner shows as toasts.
    /// The daemon owns the truth (its bounded stack, its expiry); this
    /// is the UI mirror its Show/Hide events drive, bounded at the
    /// daemon's own MAX_VISIBLE.
    notifs_toasts: Vec<notifications::Notification>,
    /// F9: the notification center (open + hosting bar).
    center_open: bool,
    center_bar: usize,
    /// F13 T3: the OSD state machine — what shows and when it expires.
    osd: osd::Osd,
    /// F13 T3: the passive overlay surface the OSD paints through.
    /// `None` after the compositor destroyed it (shows then no-op, like
    /// the banner's surface lifecycle).
    osd_overlay: Option<osd::window::OsdOverlay>,
    /// F13 T1 S4: the live gamma rig — persistent per-output
    /// zwlr_gamma_control_v1 objects, acquired lazily on the first user
    /// change, driven by the drag timer while a value is pending.
    gamma: brightness::GammaRig,
    /// Registration of the 16ms pace timer; `None` when idle (dropped).
    gamma_pace: Option<calloop::RegistrationToken>,
    /// F15 T5: registration of the drawer pace timer; `None` when every
    /// frame is settled and no grace is armed (dropped — no idle wakes).
    drawer_pace: Option<calloop::RegistrationToken>,
    /// F15 T5: the monotonic base the drawer states' Durations run on.
    drawer_clock: Instant,
    /// Set once after the event loop exists: dynamic timer registration.
    loop_handle: Option<calloop::LoopHandle<'static, Shell>>,
    /// F16 T4 (S5): the surface the compositor last gave the keyboard to
    /// that belongs to a desktop strip — keys route to the typed launcher
    /// only while this is the open launcher drawer's bottom strip.
    launcher_focus: Option<wl_surface::WlSurface>,
    /// F16 T4 (S5): the modifier state mirrored from
    /// `update_modifiers` for the launcher's key mapping.
    launcher_mods: desktop::launcher::LauncherMods,
    /// F16 T4 (S5): the most recent still-held press, kept so
    /// synthesized repeats can recover the text (SCTK computes utf8 only
    /// for real presses; compositor-synthesized repeats arrive without
    /// it — the oh-launcher window's own convention).
    launcher_held_key: Option<KeyEvent>,
    /// F16 T5 (S6): the wallpaper worker behind the `>wallpaper` picker
    /// — scans, bounded thumbnail decodes and the pick flow, all off the
    /// event loop on its one thread.
    wallpaper_worker: desktop::wallpaper::WallpaperWorker,
    /// Newest theme intent shared with the worker (see `ThemeWrite`).
    wallpaper_intent: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// F16 T4 (S5): the seat keyboard this shell registered (kept so a
    /// capability removal can release it and stop its repeat timers).
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// F16 T4 (S5): a keyboard capability that arrived before the event
    /// loop existed (the initial roundtrip runs before `loop_handle` is
    /// set). Remembered, never dropped: registration is retried once the
    /// loop handle exists (defect 1 of the L8 review).
    keyboard_pending: Option<wl_seat::WlSeat>,
    /// F16 T4 (S5): the ONE output that owns the open launcher. At most
    /// one surface in the whole shell may hold the keyboard, so opening a
    /// launcher on another output closes the others instead of letting
    /// two Exclusive surfaces fight over it.
    launcher_owner: Option<usize>,
    /// F16 T4 (S5, L16): the launcher's OWN layer surface, created when the
    /// drawer opens and destroyed when it closes. It owns the page's
    /// drawing, the keyboard and the outside-click area; the strips never
    /// take the keyboard. At most one exists shell-wide.
    launcher_surface: Option<desktop::launcher_surface::LauncherSurface>,
}

/// The notification currently displayed by the banner surface.
#[derive(Clone)]
struct BannerState {
    notification: notifications::Notification,
    size: (u32, u32),
}

/// What a banner state change needs from the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BannerConfigureAction {
    /// Attach a buffer at the configured size.
    Draw,
    /// Commit without a buffer and wait for the configure.
    Reconfigure,
    /// A configure that does not match the latest request: keep waiting.
    Ignore,
}

/// Configure lifecycle of the notification banner surface.
///
/// A layer surface must ack its initial configure before a buffer can be
/// attached, and unmapping it (hiding the banner) makes the compositor forget
/// that ack. Bufferless commits request a fresh configure; only the configure
/// for the latest request is drawn.
#[derive(Debug, Default)]
struct BannerConfigure {
    /// Size the compositor configured for the mapped surface.
    configured: Option<(u32, u32)>,
    /// Size of the latest bufferless commit still waiting for its configure.
    requested: Option<(u32, u32)>,
    /// The banner is shown; a configure for a hidden surface is stale.
    visible: bool,
}

impl BannerConfigure {
    fn show(&mut self, size: (u32, u32)) -> BannerConfigureAction {
        self.visible = true;
        if self.requested.is_none() && self.configured == Some(size) {
            BannerConfigureAction::Draw
        } else {
            self.requested = Some(size);
            BannerConfigureAction::Reconfigure
        }
    }

    fn configure(&mut self, size: (u32, u32)) -> BannerConfigureAction {
        if !self.visible {
            self.configured = None;
            self.requested = None;
            return BannerConfigureAction::Ignore;
        }
        if self.requested.is_some_and(|requested| requested != size) {
            return BannerConfigureAction::Ignore;
        }
        self.requested = None;
        self.configured = Some(size);
        BannerConfigureAction::Draw
    }

    fn hide(&mut self) {
        self.visible = false;
        self.configured = None;
        self.requested = None;
    }

    /// The size a hide commit may unmap at, if any: a banner that was never
    /// shown still holds (0,0) against its top-right anchor, and committing
    /// that is a protocol error.
    fn hide_commit(&self) -> Option<(u32, u32)> {
        let size = self.requested.or(self.configured)?;
        desktop::window::layer_request(Anchor::TOP | Anchor::RIGHT, size).map(|(_, size)| size)
    }
}

/// The banner surface's COMPLETE creation state, asserted at creation
/// and on every show (S22): smithay's unmap reset drops the pending
/// layer, anchor, margins, zone and keyboard — a banner remapping
/// without them opens at the Background default (under the windows),
/// centered instead of top-right. One function, so creation and remap
/// can never drift apart.
fn assert_banner_surface_state(layer: &LayerSurface) {
    layer.set_layer(Layer::Top);
    layer.set_anchor(Anchor::TOP | Anchor::RIGHT);
    layer.set_margin(8, 8, 8, 8);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
}

impl Shell {
    /// F15 T7: whether this output's desktop notifications drawer is
    /// showing — any progress means the corner is (still) on screen, so
    /// the per-output model carries the center model (the reference's
    /// corner IS the notification center). A closing drawer keeps
    /// showing until it settles: the page keeps its header and the
    /// corner animates shut instead of snapping.
    fn desktop_center_showing(&self, output_name: Option<&str>) -> bool {
        self.desktop_frames.iter().any(|frame| {
            frame.output_name() == output_name
                && frame.drawers().progress(desktop::drawer::Drawer::Notifications) > 0.0
        })
    }

    /// Per-bar model: workspace chips filtered to this bar's output; the
    /// clock, focused app and tray stay global across bars (T4 finishes the
    /// per-output focused app).
    fn model_for_output(&mut self, output_name: Option<&str>) -> render::BarModel {
        // F7 S3: resolve this output's focused app + title + icon. The
        // resolver caches by (name, size), so steady-state redraws are a
        // HashMap hit; only a focus change pays a filesystem lookup.
        let focused: Option<(String, Option<String>)> = match output_name {
            Some(name) => focused_app_for_output(&self.workspaces, &self.windows, name),
            None => (!self.focused_app.is_empty())
                .then(|| (self.focused_app.clone(), Some(self.focused_app_title.clone()))),
        };
        let (raw_app, title) = focused
            .map(|(app, title)| (Some(app), title.unwrap_or_default()))
            .unwrap_or((None, String::new()));
        let focused_app_icon = raw_app.as_deref().and_then(|app| {
            let resolved = self.resolver.resolve(&[], app, FOCUSED_APP_ICON_SIZE);
            resolved
        });
        let local: Vec<render::WsChip> = self
            .workspaces
            .iter()
            .filter(|ws| output_name.is_none_or(|o| ws.output == o))
            .map(|ws| render::WsChip {
                // Per-output highlight: each bar marks its own active
                // workspace (niri's is_focused is global).
                label: ws.name.clone().unwrap_or_else(|| ws.idx.to_string()),
                focused: ws.active,
                urgent: ws.urgent,
            })
            .collect();
        let mut model = render::BarModel {
            system: self.stats_sampler.as_ref().and_then(|sampler| sampler.latest()),
            // F17 T12: the weather card's snapshot (None = placeholder).
            weather: self.weather_cache,
            // F17 T12: the user card's rows (uptime refreshed on the tick).
            user: self.user_info.clone(),
            avatar: self.avatar.clone(),
            bongo: self.bongo_frames.clone(),
            bongo_frame: self.bongo_frame,
            // F17 T9 S11: the live spectrum frame while a Media tab is
            // visible and playing (None draws the static profile).
            spectrum: self
                .visualizer
                .as_ref()
                .and_then(|visualizer| visualizer.snapshot())
                .map(|(_, values)| values),
            workspaces: local,
            // Per-output focused app (T4): this output's focused workspace's
            // active window. A compositor-choice bar (output unknown yet)
            // keeps the global focused app. S10: the label carries the
            // desktop entry's human name (app-id fallback), never the
            // window title — the popout shows the title on hover.
            focused_app: raw_app
                .as_deref()
                .map(|app| human_app_name(app_names(), app))
                .unwrap_or_default(),
            focused_app_title: title,
            focused_app_icon,
            today: {
                let now = Local::now();
                Some((now.year(), now.month(), now.day()))
            },
            notif_unseen: self.notif_unseen,
            // F17 T14 (S19): the toast stack — the daemon's visible set
            // only under the desktop with the gate on, so the model is
            // the toast gate everywhere the geometry reads it. The
            // classic bar path sees an empty stack (its banner stays).
            toasts: toast_model_rows(
                self.desktop_frames.len(),
                self.bar_config.theme.notifications.enabled,
                &self.notifs_toasts,
            ),
            // F15 T7: the center model rides the horizontal center's
            // openness, or — under the desktop — this output's showing
            // notifications drawer (the corner is the center; the
            // horizontal path never runs under the desktop and the
            // desktop drawers never run without it, so exactly one of
            // the two can ever hold).
            notif_center: (self.center_open || self.desktop_center_showing(output_name))
                .then(|| render::NotifCenterModel {
                dnd: self.notif_dnd,
                rows: self
                    .notif_history
                    .iter()
                    .take(render::CENTER_MAX_ROWS)
                    .map(|entry| {
                        let body = entry.notification.body.trim();
                        let mut snippet: String = body.chars().take(48).collect();
                        if body.chars().count() > 48 {
                            snippet.push('…');
                        }
                        render::CenterRow {
                            summary: entry.notification.summary.clone(),
                            detail: format!(
                                "{} · {}",
                                entry.notification.app_name, snippet
                            ),
                            when: relative_time(entry.at, Instant::now()),
                        }
                    })
                    .collect(),
            }),
            time_text: self.time_text.clone(),
            date_text: self.date_text.clone(),
            popup_open: self.popup_open,
            brightness: self.brightness,
            hover_hora: self.hover_hora,
            hover_button: self.hover_button,
            tray: self
                .tray_items
                .iter()
                .map(|item| render::TrayChip {
                    key: item.key.clone(),
                    icon_pixmaps: item.icon_pixmap.clone(),
                    icon_name: item.icon_name.clone(),
                })
                .collect(),
            audio: self.audio_state.clone(),
            battery: self.power_battery,
            wifi: self.wifi.clone(),
            bluetooth: self.bluetooth.clone(),
            wifi_attempt: self.wifi_attempt.clone(),
            bluetooth_attempt: self.bluetooth_attempt.clone(),
            wifi_entry: self.wifi_entry.as_ref().map(|(_, entry)| render::popout::WifiEntryView {
                ssid: entry.ssid.clone(),
                mask: entry.mask(),
            }),
            status_panel: self.status_panel_open,
            power_profiles: self.power_profiles.clone(),
            media: self.media.players.clone(),
            media_art: self.artwork.art(),
            audio_mic_stale: self.audio_mic_stale,
            audio_panel: self.audio_panel_open.then(|| render::AudioPanelModel {
                // T2 S3: the drawn value prefers the live drag and, after
                // the release, the committed final value — a snapshot that
                // raced the commit never pulls the slider back.
                slider_drag: self.audio_drag.display(),
                status: self.audio_status.clone(),
                media_status: self.media_status.clone(),
                // T4: the card for the EXACT snapshot this frame renders,
                // carrying whatever artwork has loaded for its source.
                media: media_panel::panel_player(&self.media.players)
                    .map(|p| media_panel::panel_card(p, self.artwork.art())),
            }),
            output_bars: self.settings.output_bars.clone(),
            settings: self.settings_model(),
        };
        // F16 S14: the local previews. While a slider gesture is live (or its
        // final is held until the backend settles) the drawn value is the
        // pointer's, never the lagging backend echo; the seek preview rides
        // the exact player the groove was drawn for.
        if let Some(volume) = self.audio_drag.display() {
            model.audio.output.volume = Some(volume);
        }
        if let Some(drag) = self.dash_seek_drag.as_ref() {
            if let Some(player) = model
                .media
                .iter_mut()
                .find(|player| player.identity == drag.identity && player.owner == drag.owner)
            {
                if let Some(length) = player.track.length_micros {
                    player.position_micros =
                        Some((f64::from(drag.fraction) * length as f64) as u64);
                }
            }
        }
        // T4 (verification): the press-target snapshot does NOT bind
        // here — a model build may never be drawn (a bar waiting for its
        // first configure). The bind happens on actual host frame
        // submission in `draw_bar_surface`.
        model
    }

    /// Applies one SNI tray event and redraws (push-driven, like niri's).
    fn handle_tray_event(&mut self, event: tray::TrayEvent) {
        match event {
            tray::TrayEvent::Started(items) => self.tray_items = items,
            tray::TrayEvent::Added(item) | tray::TrayEvent::Updated(item) => {
                match self.tray_items.iter_mut().find(|existing| existing.key == item.key) {
                    Some(existing) => *existing = item,
                    None => self.tray_items.push(item),
                }
            }
            tray::TrayEvent::Removed(key) => self.tray_items.retain(|item| item.key != key),
        }
        let changed = self.sync_tray_popouts();
        self.dirty_all();
        if changed {
            self.apply_desktop_drawers();
        } else if !self.any_frame_pending() {
            self.draw();
        }
    }

    /// F18 T1 (S2/S3): applies one power-state event and redraws (the
    /// tray's push rule). An identical snapshot — a PropertiesChanged
    /// that moved nothing the shell draws — repaints nothing (the
    /// audio backend's unchanged gate), so daemon property churn that
    /// does not reach a pixel costs no frame.
    fn handle_power_event(&mut self, event: power::PowerEvent) {
        let unchanged = match &event {
            power::PowerEvent::Battery(battery) => self.power_battery == *battery,
            power::PowerEvent::Profiles(profiles) => self.power_profiles.as_ref() == profiles.as_ref(),
        };
        match event {
            power::PowerEvent::Battery(battery) => self.power_battery = battery,
            power::PowerEvent::Profiles(profiles) => self.power_profiles = profiles,
        }
        if !unchanged {
            self.dirty_all();
            if self.status_panel_open == Some(render::StatusPanelKind::Power) {
                // F18 T5 (S6): a battery or profile source appearing or
                // vanishing changes the page's rows — the box follows
                // (the desktop arm rides the drawer drive's re-measure).
                self.set_status_panel_surface_height();
            }
            if !self.any_frame_pending() {
                self.draw();
            }
        }
    }

    /// F18 T2 (S4): one Wi-Fi watcher/worker event. `State(None)` —
    /// no NetworkManager or no adapter — removes the icon (an absent
    /// service is a state, not a failure); the entry and its password
    /// drop with it, so a vanished NM can never leave a half-open
    /// panel holding a secret. Attempt feedback rides the panel only.
    fn handle_wifi_event(&mut self, event: wifi::WifiEvent) {
        match event {
            wifi::WifiEvent::State(state) => {
                let unchanged = self.wifi.as_ref() == state.as_ref();
                self.wifi = state;
                if self.wifi.is_none() && self.wifi_entry.is_some() {
                    // NM is gone (or no adapter): the panel cannot stay
                    // honest — close the entry, unpin, release the
                    // keyboard, drop the password buffer.
                    self.wifi_entry_end();
                }
                if !unchanged {
                    self.dirty_all();
                    // The Wi-Fi panel has the Bluetooth panel's height
                    // rule: a new network row re-measures the popout's
                    // extent through the drawer drive, so the box
                    // morphs instead of clipping the new rows.
                    if self.wifi_popout_showing() {
                        self.apply_desktop_drawers();
                    } else if self.status_panel_open.is_some() {
                        // F18 T5 (S6): the classic arm of the same rule
                        // — the panel's box follows its content, on
                        // every page change (rows, radio echo).
                        self.set_status_panel_surface_height();
                        if !self.any_frame_pending() {
                            self.draw();
                        }
                    } else if !self.any_frame_pending() {
                        self.draw();
                    }
                }
            }
            wifi::WifiEvent::Attempt(attempt) => {
                let unchanged = self.wifi_attempt.as_ref() == Some(&attempt);
                self.wifi_attempt = Some(attempt);
                if !unchanged {
                    self.dirty_all();
                    // An attempt banner changes the page's height too
                    // (the Wi-Fi state arm's extent rule).
                    if self.wifi_popout_showing() {
                        self.apply_desktop_drawers();
                    } else if self.status_panel_open.is_some() {
                        self.set_status_panel_surface_height();
                        if !self.any_frame_pending() {
                            self.draw();
                        }
                    } else if !self.any_frame_pending() {
                        self.draw();
                    }
                }
            }
        }
    }

    /// Whether any frame's Wi-Fi panel is visibly shown (the drawer
    /// drive's gate: only a shown panel owes a re-measure).
    fn wifi_popout_showing(&self) -> bool {
        self.desktop_frames.iter().any(|frame| {
            frame.current_popout() == Some(&desktop::popout::Popout::Wifi)
                && frame.popout_showing()
        })
    }

    /// F18 T3 (S5): the Bluetooth events' handler (the Wi-Fi handler's
    /// shape). No text entry rides this panel, so a vanished BlueZ only
    /// clears the state (the pill loses its slot; the box closes on
    /// the frame's own routing reset) and the scan reconcile stops the
    /// discovery on the next drive.
    fn handle_bluetooth_event(&mut self, event: bluetooth::BtEvent) {
        match event {
            bluetooth::BtEvent::State(state) => {
                let unchanged = self.bluetooth.as_ref() == state.as_ref();
                self.bluetooth = state;
                if self.bluetooth.is_none() {
                    self.bluetooth_attempt = None;
                }
                if !unchanged {
                    self.dirty_all();
                    // A new device row changes the panel page's height:
                    // the drawer drive re-measures the popout's extent
                    // and re-arms the pace timer, so the box morphs to
                    // the new height — without it the box keeps its
                    // old span and clips the new rows (and the scan
                    // reconcile rides the same choke point, so a
                    // power-on echo with the panel open starts the
                    // scan here too).
                    if self.bluetooth_popout_showing() {
                        self.apply_desktop_drawers();
                    } else if self.status_panel_open.is_some() {
                        // F18 T5 (S6): the classic arm — the box follows
                        // the rows, and the scan reconcile rides the same
                        // choke point (a power-on echo with the classic
                        // panel open starts the scan here too).
                        self.set_status_panel_surface_height();
                        self.reconcile_bluetooth_scan();
                        if !self.any_frame_pending() {
                            self.draw();
                        }
                    } else if !self.any_frame_pending() {
                        self.draw();
                    }
                }
            }
            bluetooth::BtEvent::Attempt(attempt) => {
                let unchanged = self.bluetooth_attempt.as_ref() == Some(&attempt);
                self.bluetooth_attempt = Some(attempt);
                if !unchanged {
                    self.dirty_all();
                    // An attempt banner changes the page's height too
                    // (the state arm's extent rule).
                    if self.bluetooth_popout_showing() {
                        self.apply_desktop_drawers();
                    } else if self.status_panel_open.is_some() {
                        self.set_status_panel_surface_height();
                        if !self.any_frame_pending() {
                            self.draw();
                        }
                    } else if !self.any_frame_pending() {
                        self.draw();
                    }
                }
            }
        }
    }

    /// Whether any frame's Bluetooth panel is visibly shown (the
    /// drawer drive's gate: only a shown panel owes a re-measure and
    /// only a shown panel wants the discovery).
    fn bluetooth_popout_showing(&self) -> bool {
        self.desktop_frames.iter().any(|frame| {
            frame.current_popout() == Some(&desktop::popout::Popout::Bluetooth)
                && frame.popout_showing()
        })
    }

    /// F18 T3 (S5): the scan's open-panel gate, driven from the same
    /// choke point as the Wi-Fi grab invariant: the discovery is
    /// wanted EXACTLY while a Bluetooth panel is visibly shown, and
    /// each transition sends one Start/StopScan command. The adapter's
    /// `Discovering` echo (not a local flag) is the pill's truth.
    fn reconcile_bluetooth_scan(&mut self) {
        // The gate is the WHOLE contract: the discovery is wanted
        // EXACTLY while a Bluetooth panel is visibly shown — the desktop
        // frames' popout OR the classic bar's status panel — AND the
        // radio is on. A powered-off adapter refuses StartDiscovery,
        // so the shell must not even send it (the power-on echo
        // re-drives this reconcile through the event handler and the
        // scan starts then). The adapter's `Discovering` echo (not a
        // local flag) is the pill's truth.
        let open = self.bluetooth.as_ref().is_some_and(|state| state.powered)
            && (self.bluetooth_popout_showing() || self.bluetooth_panel_showing_on_bar());
        if open == self.bluetooth_scan_open {
            return;
        }
        self.bluetooth_scan_open = open;
        if let Some(commands) = &self.bluetooth_commands {
            let _ = commands.send(if open {
                bluetooth::BtCommand::StartScan
            } else {
                bluetooth::BtCommand::StopScan
            });
        }
    }

    /// F18 T2 (S4): the central grab invariant — the password entry's
    /// keyboard grab is held EXACTLY while its page is visible. Every
    /// drawer drive (OSD announcements, drawer opens, popout takeovers
    /// and closes all funnel here) reconciles the tracked entry against
    /// the live popout: a hidden page ends the entry through the one
    /// shared release path (grab, pin and password buffer together).
    fn reconcile_wifi_entry_grab(&mut self) {
        let Some((host, _entry)) = self.wifi_entry.as_ref() else {
            return; // no entry, nothing to reconcile
        };
        let visible = match *host {
            WifiEntryHost::Frame(index) => self.desktop_frames.get(index).is_some_and(|frame| {
                let popout = frame.drawers().popout();
                wifi_entry_page_visible(popout.current(), popout.showing())
            }),
            // F18 T5 (S6): the classic bar's grab rides the panel's own
            // openness — the entry page exists exactly while the Wi-Fi
            // status panel does.
            WifiEntryHost::Bar(_) => wifi_entry_page_visible_on_bar(self.status_panel_open),
        };
        if !visible {
            self.wifi_entry_end();
        }
    }

    /// F18 T2 (S4): closes the password entry (dropping the password
    /// buffer) and releases the entry's grab through the one shared
    /// release path — the grab comes down on EVERY close path, not
    /// only when an entry is still tracked.
    fn wifi_entry_end(&mut self) {
        let Some((host, _entry)) = self.wifi_entry.take() else {
            return;
        };
        self.wifi_entry_release(host);
    }

    /// The entry's one grab release: unpin the owning surface and hand
    /// the keyboard back to the compositor (the launcher's
    /// Exclusive → None hand-back). Callers that already took the
    /// entry (the submit) pass the captured host — the release can
    /// never be skipped because the tracked entry is gone.
    fn wifi_entry_release(&mut self, host: WifiEntryHost) {
        self.wifi_focus = None;
        match host {
            WifiEntryHost::Frame(index) => {
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.drawers_mut().set_popout_pinned(false);
                    frame.set_strip_keyboard_interactivity(
                        desktop::frame::Edge::Left,
                        KeyboardInteractivity::None,
                    );
                }
            }
            // F18 T5 (S6): the bar's own layer surface gives the
            // keyboard back — the same Exclusive → None hand-back, on
            // every close path through wifi_entry_end.
            WifiEntryHost::Bar(index) => {
                if let Some(bar) = self.bars.get_mut(index) {
                    bar.layer.set_keyboard_interactivity(KeyboardInteractivity::None);
                }
            }
        }
        self.dirty_all();
        if !self.any_frame_pending() {
            self.draw();
        }
    }

    /// F16 S10: the open tray-menu popout follows tray membership. An item
    /// that vanished (or lost its menu) closes the popout and clears the
    /// cached layout; an item that re-registered its menu under the same
    /// key clears it and refetches. Returns whether anything changed (the
    /// caller re-plans and redraws).
    fn sync_tray_popouts(&mut self) -> bool {
        let now = self.desktop_now();
        let items = self.tray_items.clone();
        let mut requests: Vec<(usize, String, String, String)> = Vec::new();
        let mut changed = false;
        for index in 0..self.desktop_frames.len() {
            if !self.desktop_frames[index].drawers().popout().wants_content() {
                continue; // a closed popout keeps its identity but no watch
            }
            let current = self.desktop_frames[index].drawers().popout().current().cloned();
            let Some(desktop::popout::Popout::TrayMenu { key }) = current else {
                continue;
            };
            let identity = tray_menu_identity(&items, &key);
            match identity {
                Some((service, path)) => {
                    let fetching = self.popout_menu_target.as_ref().is_some_and(
                        |(target_index, target_key, target_service, target_path)| {
                            *target_index == index
                                && target_key == &key
                                && target_service == &service
                                && target_path == &path
                        },
                    );
                    if fetching
                        || self.desktop_frames[index].has_tray_menu(&key, &service, &path)
                    {
                        continue;
                    }
                    self.desktop_frames[index].clear_tray_menu();
                    self.desktop_frames[index].drawers_mut().set_popout_ready(false, now);
                    requests.push((index, key, service, path));
                    changed = true;
                }
                None => {
                    self.desktop_frames[index].clear_tray_menu();
                    self.desktop_frames[index].drawers_mut().dismiss_popout();
                    self.desktop_frames[index].reset_popout_routing();
                    changed = true;
                }
            }
        }
        for (index, key, service, path) in requests {
            self.popout_menu_target = Some((index, key, service.clone(), path.clone()));
            self.menu_worker.open(service, path);
        }
        changed
    }

    /// F9 S4: reconfigures the host bar to the center's height.
    fn set_center_surface_height(&mut self, rows: usize) {
        if let Some(bar) = self.bars.get_mut(self.center_bar) {
            let h = render::center_surface_height(rows);
            bar.layer.set_size(0, h);
            // R3-2: the configure may lag the request; track the request
            // so a close before delivery still restores.
            if desktop::window::commit_checked(&bar.layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, h)) {
                bar.requested.record_height(h);
            }
        }
    }

    /// F9 S3: opens the notification center on the active bar (never
    /// alongside the popout or the settings panel).
    fn open_notification_center(&mut self) {
        if self.settings.open {
            self.close_settings_panel();
        }
        if self.popup_open {
            self.set_popup_open(false);
        }
        if self.audio_panel_open {
            self.close_audio_panel();
        }
        // F18 T5 (S6): the status panel never shares the surface with
        // another panel (open_status_panel's rule, in both directions).
        if self.status_panel_open.is_some() {
            self.close_status_panel();
        }
        self.center_open = true;
        self.center_bar = self.active_bar;
        self.notif_unseen = 0;
        if let Some(bar) = self.bars.get_mut(self.center_bar) {
            bar.auto_hidden = false;
            bar.revealed = false;
        }
        let rows = self.notif_history.len().min(render::CENTER_MAX_ROWS);
        self.set_center_surface_height(rows);
        self.mark_active_dirty();
        self.maybe_draw_active();
    }

    /// F9 S4: closes the center; the surface returns to the bar and the
    /// pool releases like any other tall surface (F8 S1).
    fn close_notification_center(&mut self) {
        if !self.center_open {
            return;
        }
        self.center_open = false;
        // Verifier final block: the close lands height AND exclusive zone
        // together through the shared per-bar target — a close that set
        // only the height would strand a stale zone after a strip reload.
        self.sync_bar_geometry(self.center_bar);
        self.refresh_auto_hidden(self.center_bar);
        self.schedule_pool_shrink_and_trim(self.center_bar);
        self.mark_active_dirty();
    }

    /// F10: reconfigures the hosting bar to the audio panel's height.
    fn set_audio_panel_surface_height(&mut self) {
        if let Some(bar) = self.bars.get_mut(self.audio_panel_bar) {
            let h = render::audio_panel_surface_height(self.bar_height);
            bar.layer.set_size(0, h);
            // R3-2: the configure may lag the request; track the request
            // so a close before delivery still restores.
            if desktop::window::commit_checked(&bar.layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, h)) {
                bar.requested.record_height(h);
            }
        }
    }

    /// F10: opens the shared audio panel on the active bar (never
    /// alongside the popout, the settings panel or the center). S3: the
    /// panel's data loads on demand — opening forces one Refresh, which
    /// also revives a lost stream; no polling anywhere.
    fn open_audio_panel(&mut self) {
        if self.settings.open {
            self.close_settings_panel();
        }
        if self.popup_open {
            self.set_popup_open(false);
        }
        if self.center_open {
            self.close_notification_center();
        }
        self.audio_panel_open = true;
        self.audio_panel_bar = self.active_bar;
        // L20: an explicit host switch clears the press target — the new
        // host's submitted frame rebinds it immediately (the open tail
        // draws before returning).
        self.audio_panel_card = None;
        self.audio_drag.reset();
        // A stale failure line must not greet a fresh open (either one).
        self.audio_status = None;
        self.media_status = None;
        // F18 T5 (S6): the status panel never shares the surface with
        // the audio panel (the exclusivity is mutual).
        if self.status_panel_open.is_some() {
            self.close_status_panel();
        }
        if let Some(bar) = self.bars.get_mut(self.audio_panel_bar) {
            bar.auto_hidden = false;
            bar.revealed = false;
        }
        self.set_audio_panel_surface_height();
        if let Some(commands) = &self.audio_commands {
            let _ = commands.send(audio::AudioCommand::Refresh);
        }
        // T4: the card's artwork loads on demand — one sync per open; the
        // loader lives exactly as long as the panel (L14).
        if self.sync_displayed_artwork() {
            self.dirty_all();
        }
        self.mark_active_dirty();
        self.maybe_draw_active();
    }

    /// F10: closes the panel; the surface returns to the bar and the pool
    /// releases like any other tall surface (F8 S1).
    fn close_audio_panel(&mut self) {
        if !self.audio_panel_open {
            return;
        }
        self.audio_panel_open = false;
        self.audio_drag.reset();
        self.audio_status = None;
        self.media_status = None;
        // T4: cancel-on-close — the loader is cancelled (its generation
        // bumps so in-flight chains abort at the next hop boundary) and
        // the queued image dies with the panel (L14); the session loader
        // itself is kept (verification: recreation would restart its
        // generation clock).
        if self.artwork.close() {
            self.dirty_all();
        }
        self.audio_panel_card = None;
        // Verifier final block: height AND exclusive zone together, like
        // every other close.
        self.sync_bar_geometry(self.audio_panel_bar);
        self.refresh_auto_hidden(self.audio_panel_bar);
        self.schedule_pool_shrink_and_trim(self.audio_panel_bar);
        self.mark_active_dirty();
    }

    // --- F18 T5 (S6): the classic bar's status panel ----------------------

    /// Opens one status panel on the active bar (never alongside the
    /// audio panel, the popout, the settings panel or the center —
    /// `open_audio_panel`'s exclusivity, in both directions). The page
    /// is the framed desktop's own panel content; it draws whatever
    /// state exists, and a vanished state simply draws nothing until the
    /// wiring's event handler closes the panel (never an empty box).
    fn open_status_panel(&mut self, kind: render::StatusPanelKind) {
        // The gate at the click: a state that no longer exists opens
        // nothing (the icon should be gone already, but a race must not
        // resurrect a dead panel).
        let state_exists = match kind {
            render::StatusPanelKind::Wifi => self.wifi.is_some(),
            render::StatusPanelKind::Bluetooth => self.bluetooth.is_some(),
            render::StatusPanelKind::Power => {
                self.power_battery.is_some() || self.power_profiles.is_some()
            }
        };
        if !state_exists {
            return;
        }
        if self.settings.open {
            self.close_settings_panel();
        }
        if self.popup_open {
            self.set_popup_open(false);
        }
        if self.center_open {
            self.close_notification_center();
        }
        if self.audio_panel_open {
            self.close_audio_panel();
        }
        // A panel switch ends any open password entry first — the grab
        // lesson: the keyboard rides ONLY the visible password page, and
        // a switch hides it.
        self.wifi_entry_end();
        let switching = self.status_panel_open.is_some();
        self.status_panel_open = Some(kind);
        self.status_panel_bar = self.active_bar;
        if let Some(bar) = self.bars.get_mut(self.status_panel_bar) {
            bar.auto_hidden = false;
            bar.revealed = false;
        }
        self.set_status_panel_surface_height();
        // The Bluetooth page wants the discovery exactly while it shows.
        self.reconcile_bluetooth_scan();
        self.mark_active_dirty();
        if switching {
            // The surface already grew for the old page; the new page's
            // height applies on this draw (the size lesson: the box
            // follows the content across switches).
            self.maybe_draw_active();
        } else {
            self.maybe_draw_active();
        }
    }

    /// Closes the status panel; the surface returns to the strip and
    /// the pool releases like any other tall surface. EVERY close path
    /// funnels here, so the password entry (and its keyboard grab) ends
    /// with the panel — the grab can never outlive its page.
    fn close_status_panel(&mut self) {
        if self.status_panel_open.is_none() {
            return;
        }
        self.wifi_entry_end();
        self.status_panel_open = None;
        // The Bluetooth page's discovery ends with the page (S5's
        // scan-only-while-open rule, classic arm).
        self.reconcile_bluetooth_scan();
        self.sync_bar_geometry(self.status_panel_bar);
        self.refresh_auto_hidden(self.status_panel_bar);
        self.schedule_pool_shrink_and_trim(self.status_panel_bar);
        self.mark_active_dirty();
    }

    /// Re-syncs the host bar's grown surface with the CURRENT page size
    /// (a panel switch, new network/device rows, an attempt banner or
    /// the password entry opening all change the page — the popout size
    /// lesson: the box follows its content). A closed panel resyncs
    /// nothing (the close path restores the geometry itself).
    fn set_status_panel_surface_height(&mut self) {
        let Some(kind) = self.status_panel_open else {
            return;
        };
        let output_name = self
            .bars
            .get(self.status_panel_bar)
            .and_then(|bar| bar.output_name.clone());
        let model = self.model_for_output(output_name.as_deref());
        let h = render::status_panel_surface_height(self.bar_height, &model, kind);
        if let Some(bar) = self.bars.get_mut(self.status_panel_bar) {
            bar.layer.set_size(0, h);
            // R3-2: the configure may lag the request; track the request
            // so a close before delivery still restores.
            if desktop::window::commit_checked(&bar.layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, h)) {
                bar.requested.record_height(h);
            }
        }
    }

    /// Whether the classic status panel currently hosts the Bluetooth
    /// page (the scan reconcile's classic arm).
    fn bluetooth_panel_showing_on_bar(&self) -> bool {
        self.status_panel_open == Some(render::StatusPanelKind::Bluetooth)
    }

    /// T2 S3: sends one machine-issued drag write. A rejected send — the
    /// backend stopped — feeds the machine, which drops its transient
    /// state and latches shut until the next reset.
    fn send_drag_write(&mut self, command: audio::AudioCommand) {
        let accepted = self.audio_commands.as_ref().is_some_and(|c| c.send(command));
        if !accepted {
            self.audio_drag.on_rejected();
        }
    }

    /// T2 S3: the shared end-of-drag seam — pointer release and pointer
    /// leave both finalize the machine exactly once (T1's brightness
    /// contract). The last preview becomes the final tagged write (or
    /// joins the pending slot behind the in-flight one) and is held for
    /// display until its post-snapshot settlement.
    fn finish_audio_drag(&mut self) {
        if let Some(command) = self.audio_drag.finish(&self.audio_state.output) {
            self.send_drag_write(command);
        }
        self.redraw_bar();
    }

    /// Applies one notification event (push-driven from the D-Bus worker).
    fn handle_notification_event(&mut self, event: notifications::NotificationEvent) {
        match event {
            notifications::NotificationEvent::Show(notification) => {
                // F17 T14 (S19): the framed desktop shows its own toasts,
                // attached to the frame and styled like its notification
                // panel; the classic banner stays the horizontal bar's
                // popup. Exactly one of the two can own a shell.
                if self.desktop_frames.is_empty() {
                    self.show_banner(notification)
                } else {
                    self.show_toast(notification);
                }
            }
            notifications::NotificationEvent::Hide(id) => {
                if self.banner.as_ref().is_some_and(|b| b.notification.id == id) {
                    self.hide_banner();
                }
                self.hide_toast(id);
            }
            notifications::NotificationEvent::Received(notification) => {
                // F9 S1: every notification lands in the history — DND or
                // not — and bumps the bell badge unless the center is open
                // (entries arriving under the user's eyes are seen).
                let at = Instant::now();
                self.notif_history.push_front(NotifEntry { notification, at });
                self.notif_history.truncate(NOTIF_HISTORY_CAP);
                let unseen_before = self.notif_unseen;
                if self.center_open {
                    let rows = self.notif_history.len().min(render::CENTER_MAX_ROWS);
                    self.set_center_surface_height(rows);
                } else {
                    self.notif_unseen = self.notif_unseen.saturating_add(1);
                }
                self.mark_active_dirty();
                // F15 T5: the desktop route — the count is the drawer
                // boxes' measurement input, so the strips repaint the
                // fresh badge and an open notifications drawer re-plans
                // at this drive. An unchanged count (the open center saw
                // the entry) routes nothing, and without desktop frames
                // the horizontal path above stays the only one taken.
                if model_event_drawer_drive(
                    self.desktop_frames.len(),
                    DrawerModelEvent::Notifications {
                        count_changed: self.notif_unseen != unseen_before,
                    },
                ) {
                    for frame in &mut self.desktop_frames {
                        frame.mark_dirty();
                    }
                    self.drive_desktop_drawers();
                }
            }
        }
    }

    /// F9 S2: toggles do-not-disturb and mirrors it to the daemon.
    fn set_notification_dnd(&mut self, on: bool) {
        self.notif_dnd = on;
        if let Some(commands) = &self.notification_commands {
            let _ = commands.send(notifications::Command::SetDnd(on));
        }
        self.mark_active_dirty();
    }

    /// Applies one audio backend event (push-driven, F10 S4). Snapshots
    /// feed the two indicators, resolve the panel's transient marks and
    /// re-measure the desktop's controls height on the draw they already
    /// drive (no drawer event — the height re-plans at that driven
    /// instant); a lost stream marks the mic unknown (R1-1) but never
    /// triggers a resync loop — revival stays on-demand (the panel's
    /// Refresh), and the last snapshot keeps showing until then.
    fn handle_audio_event(&mut self, (generation, event): (u64, audio::AudioEvent)) {
        // A snapshot from any other generation is a straggler of a
        // disabled or superseded backend — drop it unapplied, deterministically,
        // whatever order the shared channel delivered it in.
        if !audio_event_is_current(generation, self.audio_generation) {
            return;
        }
        // R1-1 first: the mic-stale mark is pure bookkeeping on the
        // event, decided before the arms below consume it.
        let mic_went_stale = mic_stale_transition(&mut self.audio_mic_stale, &event);
        match event {
            audio::AudioEvent::State(state) => {
                // F17 T19 (S24): an IDENTICAL snapshot (a re-read after a
                // pulse that moved nothing, e.g. a client churn event)
                // must not repaint the whole desktop — the equal state
                // changes no pixel anywhere. The mic-stale mark and the
                // status line still resolve below; only the repaint is
                // gated.
                let unchanged = self.audio_state == state;
                // A fresh snapshot is current truth: the mic-stale mark
                // (R1-1) and the write-failure line both resolve here.
                self.audio_status = None;
                self.audio_state = state;
                // A snapshot that arrived mid-drag and killed the output
                // cancels the drag and everything held or pending through
                // the machine (verifier blocker): the release must have
                // nothing stale to commit (S2: never retry).
                self.audio_drag.on_state(&self.audio_state.output);
                // F13 S2: the same snapshot feeds the OSD — any source's
                // change (media keys, external apps, the panel's writes)
                // pops the indicator; identical forced snapshots don't.
                self.osd_sync_audio();
                if !unchanged {
                    self.dirty_all();
                    if !self.any_frame_pending() {
                        self.draw();
                    }
                }
            }
            audio::AudioEvent::StreamLost(reason) => {
                eprintln!(
                    "oh-shell audio: event stream lost: {reason}; \
                     the microphone reads unknown until the next refresh"
                );
                // F13: the mic reads unknown now — re-baseline the OSD's
                // mic memory silently so the revival refresh never pops it.
                self.osd_observe_stream_lost();
                if mic_went_stale {
                    self.dirty_all();
                    if !self.any_frame_pending() {
                        self.draw();
                    }
                }
            }
            audio::AudioEvent::WriteFailed { device, reason } => {
                // Brief surface for failed writes, in the panel itself:
                // the forced resync snapshot that follows clears it. No
                // generic toast surface exists — the banner is the
                // notification daemon's gated surface, tied to its Hide
                // lifecycle — so the status line is the fallback (S2).
                // Verification: the audio write failure reclaims the row
                // from a lingering media line — the newest outcome wins.
                // T2 S3: the machine is deliberately NOT touched here — a
                // failure (including a mute toggle's) never clears the
                // held final value; only the write's own tagged settlement
                // does, after the forced snapshot below has been applied.
                self.audio_status = Some(audio_write_status(device, &reason));
                self.media_status = None;
                eprintln!("oh-shell audio: write failed on {device:?}: {reason}");
                self.dirty_all();
                if !self.any_frame_pending() {
                    self.draw();
                }
            }
            audio::AudioEvent::VolumeSettled { tag, failed, .. } => {
                // T2 S3: the write settled AFTER its resync snapshot — the
                // hold releases with the truth already applied (releasing
                // earlier would redraw the older state). Correlated by tag:
                // a stale write's settlement (an older gesture) changes
                // nothing, and mute failures never arrive here at all. A
                // pending value — the queued final or the failure retry —
                // dispatches on the freed slot.
                let (retry, released) = self.audio_drag.on_settled(tag, failed);
                if let Some(command) = retry {
                    self.send_drag_write(command);
                }
                if released {
                    self.dirty_all();
                    if !self.any_frame_pending() {
                        self.draw();
                    }
                }
            }
        }
    }

    /// Spawns or stops the single audio backend so it exists exactly while
    /// a slot composes the audio module (F10 S5: the embedded default
    /// includes it; custom module lists opt in, their layout untouched).
    /// Runs at startup and on every live reload — no restart needed. The
    /// event channel is registered once, so this never touches the loop.
    fn sync_audio_backend(&mut self) {
        let wanted = self.bar_config.document.uses_kind(config::ModuleKind::Audio);
        match (wanted, self.audio_commands.is_some()) {
            (true, false) => {
                self.audio_generation += 1;
                let generation = self.audio_generation;
                match spawn_audio_feed_thread(generation, self.audio_events.clone()) {
                    Some(backend_events) => {
                        self.audio_commands = Some(audio::spawn(backend_events));
                    }
                    None => {
                        // R4-002: degrade, never panic. No backend runs;
                        // the indicators show explicit unavailable states
                        // and the next live reload retries the spawn once.
                        self.audio_state = audio_feed_spawn_failure_state();
                        self.audio_mic_stale = false;
                        // F13: same availability semantics as the stop arm —
                        // both devices are unknown, re-baseline silently.
                        let now = Instant::now();
                        osd_observe_unavailable(&mut self.osd, osd::OsdDevice::Output, now);
                        osd_observe_unavailable(&mut self.osd, osd::OsdDevice::Mic, now);
                        eprintln!(
                            "oh-shell audio: cannot spawn the feed thread; \
                             audio shows unavailable"
                        );
                    }
                }
            }
            (false, true) => {
                if let Some(handle) = self.audio_commands.take() {
                    // Stragglers of this backend become stale immediately:
                    // its generation dies here, before any re-spawn. The
                    // indicators reset to unavailable — device truth comes
                    // from the next backend's first snapshot. The panel's
                    // transient marks die with it: nothing is stale and
                    // nothing failed when there is no backend at all.
                    self.audio_generation += 1;
                    self.audio_state = audio::AudioState::default();
                    self.audio_mic_stale = false;
                    self.audio_status = None;
                    self.audio_drag.reset();
                    // F13: both devices are unknown now — re-baseline the
                    // OSD silently, so the next backend's first snapshot is
                    // a fresh startup baseline, never an indicator pop.
                    let now = Instant::now();
                    osd_observe_unavailable(&mut self.osd, osd::OsdDevice::Output, now);
                    osd_observe_unavailable(&mut self.osd, osd::OsdDevice::Mic, now);
                    handle.shutdown();
                }
            }
            (true, true) | (false, false) => {}
        }
    }

    /// F13 T3: feeds the shell's current audio state to the OSD and shows
    /// the indicator when a real change was accepted. The shown kind is
    /// whatever the state machine decided ("the last accepted change wins").
    fn osd_sync_audio(&mut self) {
        let changed = osd_observe_audio(&mut self.osd, &self.audio_state, Instant::now());
        self.osd_dispatch_changed(changed);
    }

    /// F13 T3: `StreamLost` — the mic reads unknown, re-baseline silently.
    fn osd_observe_stream_lost(&mut self) {
        osd_observe_stream_lost(&mut self.osd, Instant::now());
    }

    /// F13 T3: the real dispatch — the only place that reaches the
    /// overlay's show, wrapped around the shared [`osd_dispatch`] seam the
    /// pipeline test drives with a fake sink. F16 S7: framed-desktop mode
    /// diverts — the change opens the OSD panel (its hideDelay arms) and
    /// the pill never appears there; the horizontal bar keeps the pill,
    /// untouched.
    fn osd_dispatch_changed(&mut self, changed: bool) {
        let framed = self.desktop_enabled();
        {
            let mut overlay = self.osd_overlay.as_mut();
            osd_dispatch(&mut self.osd, changed, &mut move |kind| {
                if !framed {
                    if let Some(overlay) = overlay.as_mut() {
                        overlay.show(kind);
                    }
                }
            });
        }
        if framed && changed && !self.slider_gesture.active() {
            self.osd_announce_panel();
        }
    }

    /// F13 T3: consumes the shared 500ms tick — hides the overlay exactly
    /// once, at the expiry deadline. The shell's existing brightness-debounce
    /// timer is the cadence; the OSD adds no polling of its own.
    fn osd_tick(&mut self) {
        if self.osd.tick(Instant::now()) {
            if let Some(overlay) = &mut self.osd_overlay {
                overlay.hide();
            }
        }
    }

    /// F13 S3/T1: the single write path for a shell brightness change — the
    /// real fields and the real overlay show sink wrapped around the free
    /// [`store_brightness`] seam the pipeline test drives, plus the live
    /// gamma push (lazy acquisition on the first change, latest-only writes
    /// paced by the drag timer). Returns whether the value moved. F16 S7:
    /// framed mode diverts the show — the change opens the OSD panel, the
    /// pill stays a horizontal-bar thing.
    fn store_brightness(&mut self, v: f32) -> bool {
        let framed = self.desktop_enabled();
        let changed = {
            let mut overlay = self.osd_overlay.as_mut();
            store_brightness(
                &mut self.brightness,
                &mut self.osd,
                v,
                Instant::now(),
                &mut move |kind| {
                    if !framed {
                        if let Some(overlay) = overlay.as_mut() {
                            overlay.show(kind);
                        }
                    }
                },
            )
        };
        if framed && changed && !self.slider_gesture.active() {
            self.osd_announce_panel();
        }
        let (registry, outputs) = (&self.registry_state, &self.output_state);
        self.gamma.target(v, registry, outputs, &self.qh);
        self.arm_gamma_pace();
        changed
    }

    /// F13 T1 S4: a new drag starts — clear the failure latch so the rig
    /// retries acquisition this gesture.
    fn gamma_begin(&mut self) {
        let (registry, outputs) = (&self.registry_state, &self.output_state);
        self.gamma.begin(registry, outputs, &self.qh);
    }

    /// T1 S2: the shared end-of-drag seam — pointer release and pointer
    /// leave both finalize the active brightness drag exactly once. The
    /// value was applied live during the drag, so finalizing means the
    /// immediate final commit; a drag that was already finished is a no-op
    /// (no double commit) and stale later motion finds no drag.
    fn finish_brightness_drag(&mut self) {
        if brightness_drag_end(&mut self.slider_drag) {
            self.gamma_commit();
        }
    }

    /// F13 T1 S2/S4: release — the final value applies immediately.
    fn gamma_commit(&mut self) {
        let v = self.brightness;
        let (registry, outputs) = (&self.registry_state, &self.output_state);
        self.gamma.commit(v, registry, outputs, &self.qh);
        self.arm_gamma_pace();
    }

    /// F13 T1 S4: the 16ms pace timer exists only while a value is pending
    /// on a READY control (a live drag) — no idle wakeups; a value retained
    /// solely for async sizing is served by the sized event, and the timer
    /// drops itself at the first idle tick.
    fn arm_gamma_pace(&mut self) {
        if self.gamma_pace.is_some() || !self.gamma.pace_relevant() {
            return;
        }
        let Some(handle) = &self.loop_handle else {
            return;
        };
        let pace = handle.insert_source(
            Timer::from_duration(brightness::PACE),
            |_, (), state: &mut Shell| {
                let (registry, outputs) = (&state.registry_state, &state.output_state);
                state.gamma.pace_tick(registry, outputs, &state.qh);
                if state.gamma.pace_relevant() {
                    TimeoutAction::ToDuration(brightness::PACE)
                } else {
                    state.gamma_pace = None;
                    TimeoutAction::Drop
                }
            },
        );
        self.gamma_pace = pace.ok();
    }

    /// F16 S14: marks the strip the live slider gesture paints dirty.
    fn mark_slider_strip_dirty(&mut self) {
        let Some((index, edge)) = self.slider_edge else {
            return;
        };
        if let Some(frame) = self.desktop_frames.get_mut(index) {
            frame.mark_edge_dirty(edge);
        }
    }

    /// F16 S14: arms the paced paint timer (the display frame cadence) while
    /// a latest value waits behind the closed pace window.
    fn arm_slider_pace(&mut self) {
        if self.slider_pace.is_some() || !self.slider_gesture.owes_paint() {
            return;
        }
        let Some(handle) = &self.loop_handle else {
            return;
        };
        let pace = handle.insert_source(
            Timer::from_duration(SLIDER_PACE),
            |_, (), state: &mut Shell| {
                state.slider_pace = None;
                state.slider_pace_tick();
                TimeoutAction::Drop
            },
        );
        self.slider_pace = pace.ok();
    }

    /// F16 S14: the paced paint — flush the latest value once and repaint only
    /// its strip; an early tick re-arms instead of painting twice.
    fn slider_pace_tick(&mut self) {
        match self.slider_gesture.pace_tick(Instant::now()) {
            Some(_) => {
                self.mark_slider_strip_dirty();
                self.draw_desktop();
            }
            None => self.arm_slider_pace(),
        }
    }

    /// F16 S14: the paint half of one motion: paint now when the pace allows,
    /// otherwise leave the strip dirty for the paced tick.
    fn slider_repaint(&mut self, step: SliderStep) {
        self.mark_slider_strip_dirty();
        if step.paint {
            self.draw_desktop();
        } else {
            self.arm_slider_pace();
        }
    }

    /// F16 S14: ends the gesture's paint pacing and paints the final value
    /// once (the hardware final is the caller's gamma commit / audio finish).
    fn slider_finish_paint(&mut self) {
        if let Some(token) = self.slider_pace.take() {
            if let Some(handle) = &self.loop_handle {
                handle.remove(token);
            }
        }
        self.mark_slider_strip_dirty();
        self.draw_desktop();
        self.slider_edge = None;
    }

    /// F13 T3: live reload may swap the theme — rebuild the pill's colors
    /// from the now-active one. The next frame paints with it.
    fn sync_osd_theme(&mut self) {
        let style = osd_style(&self.bar_config.theme);
        if let Some(overlay) = &mut self.osd_overlay {
            overlay.restyle(style);
        }
    }

    /// Applies one media backend event (push-driven, F11 S2). The player
    /// list is the retained truth (paused players stay for T4); the island
    /// displays only the active player, so every applied event just
    /// dirties the bar and the next frame decides visibility. The decision
    /// layer is the pure [`apply_media_event`] reducer; this method only
    /// gates the generation and runs the draw tail.
    fn handle_media_event(&mut self, (generation, event): (u64, media::MediaEvent)) {
        // Verification: staleness rejects BEFORE ANY EFFECT — a straggler
        // of a stopped backend must not paint a status line, resync the
        // panel artwork, or even dirty a bar. (The lifecycle re-checks
        // the same gate around the reducer: defense in depth.)
        if !media_event_is_current(generation, self.media.generation) {
            return;
        }
        // The lifecycle runs the production reducer (apply_media_event);
        // this method runs the draw tail and the open panel's follow-ups.
        let failed = match &event {
            media::MediaEvent::CommandFailed { identity, reason, .. } => {
                Some((identity.clone(), reason.clone()))
            }
            _ => None,
        };
        // F17 T19 (S24): what the shell can show BEFORE the event — an
        // event that moves no visible pixel (a browser's 1 Hz progress
        // tick while every media surface is closed) must not repaint the
        // whole desktop.
        let island_before = media_island_summary(&self.media.players);
        let surface_open_before = self.media_surface_visible();
        self.media.handle_event((generation, event));
        if self.audio_panel_open {
            // T4: a failed command surfaces on the panel's status line
            // (like the audio write-failure line); the next applied state
            // event re-proves the card and clears the line.
            status_row_after_media_event(failed, &mut self.media_status);
        }
        // The shown media surface may have changed (track change, source
        // loss, pause, player switch): one artwork sync per applied event.
        if self.sync_displayed_artwork() {
            self.dirty_all();
        }
        // F17 T9 S11: the visualizer follows the same status changes — a
        // pause kills cava, a play (with the Media tab visible) respawns
        // it. The draw tail below repaints either way.
        self.sync_visualizer();
        // F17 T12: the bongo pace follows too — a pause disarms the
        // 100ms timer, a play (Dashboard tab visible) arms it.
        self.sync_bongo_pace();
        // F17 T19 (S24): the redraw gate. An OPEN media surface (audio
        // panel, dashboard media tab, controls drawer) keeps the old
        // contract — every state change repaints (the seek groove and
        // the card move with position updates). With every media surface
        // closed, only the island summary is visible: an event that
        // changes nothing there (position, capabilities, a paused
        // player's metadata) costs no repaint at all.
        if surface_open_before
            || self.media_surface_visible()
            || media_island_summary(&self.media.players) != island_before
        {
            self.dirty_all();
            if !self.any_frame_pending() {
                self.draw();
            }
        }
    }

    /// F17 T19 (S24): whether any surface is currently SHOWING media —
    /// the horizontal bar's audio panel, any open dashboard drawer (the
    /// overview tab's card adds an album line and a progress ring the
    /// closed island never shows), or the desktop controls drawer (the
    /// audio panel page's card). These keep the old contract — every
    /// state change repaints. The cost is bounded: [`dash_seek_tick`]
    /// already dirties at 500 ms while a dashboard is open, so the events
    /// only sharpen what that tick paints. Pure over the live state so
    /// tests pin the redraw gate's open branch.
    fn media_surface_visible(&self) -> bool {
        self.audio_panel_open
            || self.desktop_frames.iter().any(|frame| {
                let drawers = frame.drawers();
                drawers.is_open(desktop::drawer::Drawer::Controls)
                    || drawers.is_open(desktop::drawer::Drawer::Dashboard)
            })
    }

    /// F11 T4: one artwork sync for the panel's displayed card. The card
    /// (and its source) come from the SAME pure selection the renderer
    /// uses ([`media_panel::panel_player`]), so the requested source is
    /// always the displayed one. Returns whether the image changed.
    fn sync_displayed_artwork(&mut self) -> bool {
        // The artwork belongs to whichever media surface is showing: the
        // audio panel on the horizontal bar or the dashboard drawer on the
        // desktop. Closed surfaces want nothing, so nothing is fetched and
        // an in-flight load is cancelled (L14) — no wakeup outlives them.
        let wanted = (self.audio_panel_open || self.dashboard_open())
            .then(|| media_panel::panel_player(&self.media.players))
            .flatten()
            .and_then(|player| media::artwork_source(&self.media.players, player));
        let events = self.artwork_events.clone();
        self.artwork
            .sync(wanted, || artwork::ArtworkLoader::new(events.clone()))
    }

    /// F11 T4 (verification): the artwork/card teardown that MUST
    /// accompany every path that hides the panel without the surface
    /// work of a real close — the popout takeover resets the raw flags
    /// (no intermediate commit), and the removed-host path dies with the
    /// surface. The loader and the press-target snapshot need the same
    /// treatment either way: cancel everything outstanding, drop the
    /// loaded image, clear the card and both status lines.
    fn reset_panel_state(&mut self) {
        self.audio_drag.reset();
        self.audio_status = None;
        self.media_status = None;
        if self.artwork.close() {
            self.dirty_all();
        }
        self.audio_panel_card = None;
    }

    /// F11 T4: applies one artwork loader event (push-driven).
    /// [`ArtworkPanel::handle_event`] gates the generation against the
    /// LIVE loader — a closed panel's stragglers drop unapplied — and the
    /// draw tail mirrors the media feed's.
    fn handle_artwork_event(&mut self, event: (u64, artwork::ArtworkEvent)) {
        if self.artwork.handle_event(event) {
            self.dirty_all();
            if !self.any_frame_pending() {
                self.draw();
            }
        }
    }

    /// F11 T4: one media-button press inside the panel. The command is
    /// built from the card the visible frame rendered
    /// (`audio_panel_card`) — identity and owner verbatim,
    /// capability-gated — and sent to the running backend; the backend
    /// rejects it if that owner no longer owns the player (L6). No card,
    /// no backend or a missing capability = inert press.
    fn media_panel_press(&mut self, button: media_panel::MediaButton) {
        let Some(card) = self.audio_panel_card.clone() else {
            return;
        };
        let Some(command) = media_panel::transport_command(&card, button) else {
            return;
        };
        if let Some(backend) = &self.media.backend {
            // Explicit trait call: the seam IS the contract (inherent
            // method resolution would bypass it silently).
            MediaBackendHandle::send(backend, command);
            self.redraw_bar();
        }
    }

    /// Spawns or stops the single media backend so it exists exactly while
    /// a slot composes the media module (F11 S2, mirroring the audio gate:
    /// the embedded default includes it; custom module lists opt in, their
    /// layout untouched). Runs at startup and on every live reload — no
    /// restart needed. The event channel is registered once, so this never
    /// touches the loop.
    fn sync_media_backend(&mut self) {
        let wanted = self.bar_config.document.uses_kind(config::ModuleKind::Media);
        // The spawn boundary: one feed thread per generation forwarding
        // into the session channel, then the owning backend handle. The
        // lifecycle owns both arms (spawn, stop, R4-002 degradation).
        let events = self.media_events.clone();
        self.media.sync(wanted, |generation| {
            spawn_media_feed_thread(generation, events.clone())
                .map(|backend_events| media::spawn(backend_events))
        });
        // Verification: a reload that REMOVED the media module stopped
        // the backend and reset the tracked players — with the panel
        // open, the displayed source just disappeared and no media event
        // will ever announce it: resync here (cancel, placeholder), and
        // a media failure line about a dead player clears.
        if self.audio_panel_open {
            self.media_status = None;
            if self.sync_displayed_artwork() {
                self.dirty_all();
            }
        }
    }

    /// Shows (or replaces) the banner. The surface is committed only when its
    /// size changes; a same-size replacement just draws a new buffer. Every
    /// show re-asserts the surface's complete creation state (S22).
    fn show_banner(&mut self, notification: notifications::Notification) {
        if !self.desktop_frames.is_empty() {
            // F17 T14 (S19): the desktop's toasts own the popup; a
            // lingering classic banner (a style switch mid-banner)
            // retires instead of doubling the corner.
            if self.banner.is_some() {
                self.hide_banner();
            }
            return;
        }
        if self.banner_layer.is_none() {
            return;
        }
        let layout = render::banner_layout(
            &mut self.engine,
            &notification,
            &self.bar_config.theme,
        );
        let size = (layout.width, layout.height);
        // The one layer-surface rule: a zero-sized banner has nothing to
        // paint and must not commit a zero dimension against its top-right
        // anchor (the live-crash class).
        let Some((_, size)) =
            desktop::window::layer_request(Anchor::TOP | Anchor::RIGHT, size)
        else {
            self.banner = None;
            self.banner_configure.hide();
            return;
        };
        self.banner = Some(BannerState { notification, size });

        let action = self.banner_configure.show(size);
        if let Some(layer) = &self.banner_layer {
            // The complete creation state rides every show (S22): an unmap
            // reset drops the pending layer, anchor and margins — a banner
            // remapping without them opens centered at Background, under
            // the windows. Same function as creation; identical state is
            // harmless on a still-mapped banner.
            assert_banner_surface_state(layer);
            layer.set_size(size.0, size.1);
            if action == BannerConfigureAction::Reconfigure {
                desktop::window::commit_checked(layer, Anchor::TOP | Anchor::RIGHT, size);
            }
        }
        if action == BannerConfigureAction::Draw {
            self.draw_banner();
        }
    }

    /// Unmaps the banner (null buffer) and forgets the displayed notification.
    fn hide_banner(&mut self) {
        if let Some(layer) = &self.banner_layer {
            // Never unmap a banner that was never shown: it holds (0,0)
            // against a top-right anchor, and that commit is a protocol
            // error.
            if let Some(size) = self.banner_configure.hide_commit() {
                layer.wl_surface().attach(None, 0, 0);
                desktop::window::commit_checked(layer, Anchor::TOP | Anchor::RIGHT, size);
            }
        }
        self.banner = None;
        self.banner_configure.hide();
    }

    /// F17 T14: spawns the notification daemon and registers its feed —
    /// startup's path and a live `[notifications] enabled` toggle's
    /// alike. Idempotent: a running daemon keeps running (its name
    /// claim, its takeover watch and its stack are the worker's own).
    fn enable_notification_daemon(&mut self) {
        if self.notification_commands.is_some() {
            return;
        }
        let Some(handle) = self.loop_handle.clone() else {
            return;
        };
        let (notification_tx, notification_rx) = channel::<notifications::NotificationEvent>();
        self.notification_commands = Some(notifications::spawn(notification_tx));
        if let Err(err) =
            handle.insert_source(notification_rx, |event, (), state: &mut Shell| {
                if let Event::Msg(notification) = event {
                    state.handle_notification_event(notification);
                }
            })
        {
            eprintln!("oh-shell notifications: cannot register the feed: {err}");
        }
    }

    /// A click anywhere on the banner dismisses it (reason 2 in the worker).
    fn dismiss_banner(&mut self) {
        if let Some(banner) = &self.banner {
            if let Some(commands) = &self.notification_commands {
                let _ = commands.send(notifications::Command::Dismiss(banner.notification.id));
            }
        }
        self.hide_banner();
    }

    /// F17 T14: pushes one toast into the corner's mirror (newest first,
    /// bounded at the daemon's own stack bound; `replaces_id` updates in
    /// place) and lets the draw drive the corner's presence. A click
    /// dismisses (the press route); expiry is the daemon's own push.
    fn show_toast(&mut self, notification: notifications::Notification) {
        let id = notification.id;
        self.notifs_toasts.retain(|live| live.id != id);
        self.notifs_toasts.insert(0, notification);
        self.notifs_toasts.truncate(notifications::MAX_VISIBLE);
        self.mark_toast_strip_dirty();
    }

    /// F17 T14: removes one toast — expiry, dismissal, CloseNotification
    /// or a bounded-stack eviction past the daemon's bound — and lets
    /// the draw drive the corner's retraction. An id that already left
    /// consumes silently (a stale echo).
    fn hide_toast(&mut self, id: u32) {
        if self.notifs_toasts.iter().any(|live| live.id == id) {
            self.notifs_toasts.retain(|live| live.id != id);
            self.mark_toast_strip_dirty();
        }
    }

    /// F17 T14: the toast stack repaints the PRIMARY frame's top strip
    /// (the corner rides it, exactly one shell output owns toasts) and
    /// the drawer bridge re-plans over the morphing box. Push-driven
    /// like every notification path: no idle timers.
    fn mark_toast_strip_dirty(&mut self) {
        if let Some(frame) = self.desktop_frames.first_mut() {
            frame.mark_edge_dirty(desktop::frame::Edge::Top);
        }
        self.drive_desktop_drawers();
    }

    /// F15 T10 S5: the per-frame scratch canvas for one surface owner.
    /// Draw paths paint into a tiny_skia pixmap, copy it into the shm
    /// pool and drop it — pure alloc/free churn every frame. The scratch
    /// pixmap is kept on the owner and reused instead: same size → the
    /// same canvas comes back, cleared to transparent exactly like a
    /// fresh allocation; a changed size reallocates.
    fn take_scratch_pixmap(
        scratch: &mut Option<tiny_skia::Pixmap>,
        width: u32,
        height: u32,
    ) -> tiny_skia::Pixmap {
        let reused = scratch.take().filter(|p| p.width() == width && p.height() == height);
        match reused {
            // Same size: clear to transparent (a fresh canvas is zeroed)
            // and hand back the exact allocation the last frame used.
            Some(mut p) => {
                p.data_mut().fill(0);
                p
            }
            None => tiny_skia::Pixmap::new(width, height).expect("failed to allocate pixmap"),
        }
    }

    /// Renders the current banner into its own shm pool and commits it.
    fn draw_banner(&mut self) {
        let Some(banner) = self.banner.clone() else { return };
        let Some(layer) = self.banner_layer.as_ref() else { return };
        let Some(pool) = self.banner_pool.as_mut() else { return };

        let scale = self.scale;
        let width = banner.size.0 * scale;
        let height = banner.size.1 * scale;
        let stride = (width * 4) as i32;
        let (buffer, canvas) = match pool.create_buffer(
            width as i32,
            height as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(buffer) => buffer,
            Err(err) => {
                eprintln!("oh-shell notifications: cannot create banner buffer: {err}");
                return;
            }
        };
        let mut pixmap = Self::take_scratch_pixmap(&mut self.banner_scratch, width, height);
        render::draw_banner(
            &mut pixmap,
            &mut self.engine,
            &banner.notification,
            &self.bar_config.theme,
            scale as f32,
        );
        render::rgba_to_bgra(pixmap.data(), canvas);
        // F15 T10 S5: hand the scratch canvas back before the fallible
        // surface ops (the painted bytes are already copied out).
        self.banner_scratch = Some(pixmap);

        layer.wl_surface().set_buffer_scale(scale as i32);
        layer
            .wl_surface()
            .damage_buffer(0, 0, width as i32, height as i32);
        if let Err(err) = buffer.attach_to(layer.wl_surface()) {
            eprintln!("oh-shell notifications: cannot attach banner buffer: {err}");
            return;
        }
        desktop::window::commit_checked(layer, Anchor::TOP | Anchor::RIGHT, banner.size);
    }

    /// Renders the bar into a pooled shm buffer and commits it. Arms a frame
    /// callback; when the compositor answers and nothing is dirty, the loop
    /// goes quiet again (zero wakeups between pushes).
    /// Draws every bar that owes a frame; per-bar dirty gates the work. A
    /// bar with a frame callback still in flight is skipped (no double-arms).
    fn draw(&mut self) {
        let count = self.bars.len();
        for idx in 0..count {
            if self.bars[idx].dirty && !self.bars[idx].frame_pending {
                self.draw_bar_surface(idx);
            }
        }
        // F15 T4: the desktop strips consume the same dirty sweep with the
        // real per-output BarModel (clock, workspaces, focus...).
        self.draw_desktop();
    }

    /// F15 T4: redraws every dirty desktop strip set, one BarModel per
    /// output. Strips whose configure has not landed yet stay parked (the
    /// lifecycle gate) and draw on their configure instead.
    /// S27 pacing: one strip's frame callback fired — the compositor
    /// released the previous frame, the commit gate opens. Redraw what
    /// the strip still owes through the same sweep (strips whose gates
    /// are still closed hold their dirty flags for their own callbacks).
    fn desktop_strip_frame(&mut self, surface: &wl_surface::WlSurface) {
        let Some(index) = self.desktop_frames.iter().position(|frame| frame.owns_surface(surface))
        else {
            return; // a removed frame's late callback: nothing to release
        };
        self.desktop_frames[index].release_strip_frame(surface);
        self.draw_desktop();
    }

    /// F15 T4: redraws every dirty desktop strip set, one BarModel per
    /// output. Strips whose configure has not landed yet stay parked (the
    /// lifecycle gate) and draw on their configure instead.
    fn draw_desktop(&mut self) {
        // The dashboard's cover art follows its openness: opening starts
        // one fetch, closing cancels it. Synced before the models are
        // built so this very frame paints the art that already loaded.
        if self.sync_displayed_artwork() {
            for frame in &mut self.desktop_frames {
                frame.mark_dirty();
            }
        }
        // F17 T9 S11: the spectrum crown's process rides the same sync
        // points — every desktop draw covers open/close/tab-switch, and
        // media events cover pause/play/player switches. F17 T12: the
        // bongo pace rides them the same way.
        self.sync_visualizer();
        self.sync_bongo_pace();
        for idx in 0..self.desktop_frames.len() {
            if !self.desktop_frames[idx].any_dirty() {
                continue;
            }
            let name = self.desktop_frames[idx].output_name().map(str::to_string);
            let model = self.model_for_output(name.as_deref());
            let now = self.desktop_now();
            self.desktop_frames[idx].draw(&mut self.engine, &model, &self.bar_config, now, &self.qh);
        }
    }

    /// F15 T4 (R3-1): the most reliable output size a frame must honor —
    /// reported logical size, else current mode adjusted for transform
    /// and scale; also the adoption clamp. `None` while neither is known.
    fn desktop_max_screen(&self, output: Option<&wl_output::WlOutput>) -> Option<(u32, u32)> {
        self.output_state.info(output?).and_then(|info| output_screen_size(&info))
    }

    /// Draws one bar surface: its own pool, canvas and hit-test layout.
    fn draw_bar_surface(&mut self, idx: usize) {
        // Model first: it reads global data; the rest borrows the bar.
        let output_name = self.bars.get(idx).and_then(|bar| bar.output_name.clone());
        let model = self.model_for_output(output_name.as_deref());
        let scale = self.scale;
        let Some(bar) = self.bars.get_mut(idx) else {
            return;
        };
        if bar.width <= 1 {
            // No real size yet; the first configure triggers the actual draw.
            bar.dirty = true;
            return;
        }
        let width = bar.width * scale; // buffer pixels
        let height = bar.height * scale;
        let stride = (width * 4) as i32;

        // Swap in the shrunken pool before allocating a frame buffer. Safe
        // here: draw only runs with the previous frame released, so no
        // buffer from the old pool is in flight.
        if let Some(need) = bar.pending_pool_shrink.take() {
            match SlotPool::new(need, &self.shm) {
                Ok(pool) => bar.pool = pool,
                Err(err) => {
                    eprintln!("oh-shell: pool shrink failed ({err}); keeping oversized pool")
                }
            }
        }

        let (buffer, canvas) = bar
            .pool
            .create_buffer(width as i32, height as i32, stride, wl_shm::Format::Argb8888)
            .expect("failed to create shm buffer");

        let mut pixmap =
            Self::take_scratch_pixmap(&mut bar.scratch, width, height);
        let frame_drawn;
        if bar.auto_hidden {
            // Reveal strip: a fully transparent canvas — the bar hides by
            // shrinking, never by an invisible full-height surface that
            // would steal the window's clicks (F6 S3). No hit-test layout.
            bar.layout = None;
            frame_drawn = false;
        } else {
            let layout = render::draw_bar(
                &mut pixmap,
                &mut self.engine,
                &model,
                &self.bar_config,
                scale as f32,
            );
            bar.layout = Some(layout);
            frame_drawn = true;
        }
        render::rgba_to_bgra(pixmap.data(), canvas);

        // Spike debug: OH_SHELL_DUMP=/path.png saves the raw render and exits.
        if idx == 0 {
            if let Ok(path) = std::env::var("OH_SHELL_DUMP") {
                let png = pixmap.encode_png().expect("failed to encode debug dump");
                std::fs::write(&path, png).expect("failed to save debug dump");
                std::process::exit(0);
            }
        }
        // F15 T10 S5: hand the scratch canvas back for the next frame.
        bar.scratch = Some(pixmap);

        bar.layer
            .wl_surface()
            .set_buffer_scale(scale as i32);
        bar.layer.wl_surface().damage_buffer(0, 0, width as i32, height as i32);
        bar.frame_pending = true;
        bar.layer
            .wl_surface()
            .frame(&self.qh, FrameCallbackData(bar.layer.wl_surface().clone()));
        buffer
            .attach_to(bar.layer.wl_surface())
            .expect("failed to attach buffer");
        // The bar keeps width 0 (both side anchors stretch it) and the
        // configured height.
        desktop::window::commit_checked(&bar.layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, bar.height));
        bar.dirty = false;
        // T4 (L19 blocker 1): the press-target snapshot binds ONLY on an
        // actual HOST panel frame submission. Non-host draws are not
        // involved at all — a non-host bar redrawing while host A's
        // panel is open must never invalidate A's snapshot.
        let panel_visible_on_host = self.audio_panel_open && self.audio_panel_bar == idx;
        if panel_visible_on_host {
            let model_card = model.audio_panel.as_ref().and_then(|p| p.media.clone());
            bind_panel_card(
                frame_drawn,
                panel_visible_on_host,
                model_card,
                &mut self.audio_panel_card,
            );
        }
    }

    /// Marks every bar dirty (a global data change: tray, niri event —
    /// the clock rides the narrower [`Self::dirty_clock`]).
    fn dirty_all(&mut self) {
        for bar in &mut self.bars {
            bar.dirty = true;
        }
        // F15 T4: the desktop strips ride the same sweep.
        for frame in &mut self.desktop_frames {
            frame.mark_dirty();
        }
    }

    /// T10: marks the clock surfaces dirty only — the 10s tick changes
    /// the time string, and no other pixels depend on it. On the
    /// desktop that is the LEFT strip's rail clock
    /// ([`DesktopFrame::mark_clock_strip_dirty`]); on the horizontal-bar
    /// path the clock rides the bars as always. Workspaces, tray and
    /// the drawer pages keep their `dirty_all` sweeps, and the drawer
    /// dashboard's own clock updates at the drawer's next driven
    /// redraw.
    fn dirty_clock(&mut self) {
        for bar in &mut self.bars {
            bar.dirty = true;
        }
        for frame in &mut self.desktop_frames {
            frame.mark_clock_strip_dirty();
        }
    }

    fn any_frame_pending(&self) -> bool {
        self.bars.iter().any(|bar| bar.frame_pending)
    }

    /// Marks the bar under the pointer dirty (hover, drags, panel edits).
    fn mark_active_dirty(&mut self) {
        if let Some(bar) = self.bars.get_mut(self.active_bar) {
            bar.dirty = true;
        }
    }

    /// Redraws the active bar when it owes a frame (old dirty+draw pair,
    /// scoped to the bar the gesture is on).
    fn maybe_draw_active(&mut self) {
        let (dirty, pending) = match self.bars.get(self.active_bar) {
            Some(bar) => (bar.dirty, bar.frame_pending),
            None => return,
        };
        if dirty && !pending {
            self.draw_bar_surface(self.active_bar);
        }
    }

    fn bar_index_by_surface(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.bars
            .iter()
            .position(|bar| bar.layer.wl_surface().id() == surface.id())
    }

    fn bar_index_by_layer(&self, layer: &LayerSurface) -> Option<usize> {
        self.bars
            .iter()
            .position(|bar| bar.layer.wl_surface().id() == layer.wl_surface().id())
    }

    /// Removes a bar and clamps the gesture/popup indices; the tray menu
    /// follows the first remaining output. `exit_on_empty` is true only for
    /// output death (nothing left to serve): a config-driven removal may
    /// legally reach zero bars — the shell stays alive and the watcher
    /// recreates bars when the config re-enables them (F6 recovery).
    fn remove_bar(&mut self, idx: usize, exit_on_empty: bool) {
        if idx >= self.bars.len() {
            return;
        }
        // An open center on the removed bar dies with it.
        if self.center_open && self.center_bar == idx {
            self.center_open = false;
        }
        // F10 (verifier blocker): the panel follows its host surface when
        // lower-index removals shift positions, and dies with a removed
        // host. The recompute must run on EVERY removal — a removal before
        // the host changes its index too, and a stale index would point
        // the close/height calls at the wrong surface.
        match audio_panel_host_after_removal(
            self.audio_panel_open.then_some(self.audio_panel_bar),
            idx,
        ) {
            None => {
                // Verification: the panel dies with the removed host —
                // through the SAME teardown as a real close (artwork
                // cancel, card, both status lines), not raw flag resets.
                self.audio_panel_open = false;
                self.reset_panel_state();
            }
            Some(host) => {
                // L20 residual: the host SURVIVED the removal — the same
                // physical bar even when a lower-index removal reindexed
                // it, same rendered frame, and no new submission is
                // scheduled after a pure reindex. The submitted target is
                // KEPT so the transport stays live; actual closure (the
                // `None` arm above) and the explicit switch
                // (`open_audio_panel`) are the only clears.
                self.audio_panel_bar = host;
            }
        }
        // F18 T5 (S6): the classic status panel follows its host exactly
        // like the audio panel: a lower-index removal reindexes the
        // host, the host's own removal closes the panel (its entry and
        // keyboard grab die with it through the shared close path).
        if let Some(host) = self.status_panel_open.map(|_| self.status_panel_bar) {
            if host == idx {
                self.close_status_panel();
            } else if host > idx {
                self.status_panel_bar = host - 1;
            }
        }
        // The classic settings panel follows its host exactly like the
        // audio panel (L8 S3 #11): a lower-index removal REINDEXES the
        // host — the same physical bar keeps hosting, enlarged canvas and
        // all — and the host's own removal closes the panel. The closing
        // path re-asserts the surviving bars' geometry below: an enlarged
        // input surface must never outlive the panel.
        let mut settings_host_died = false;
        if self.settings.open {
            match settings_host_after_removal(Some(self.popup_bar), idx) {
                None => {
                    settings_host_died = true;
                    self.settings.open = false;
                    self.settings.drag = None;
                    self.settings.hover_swatch = None;
                }
                Some(host) => self.popup_bar = host,
            }
        }
        self.bars.remove(idx);
        if self.active_bar >= self.bars.len() {
            self.active_bar = self.bars.len().saturating_sub(1);
        }
        if self.popup_bar >= self.bars.len() {
            self.popup_bar = self.bars.len().saturating_sub(1);
            if self.popup_open {
                self.popup_open = false;
            }
            if self.settings.open {
                self.settings.open = false;
                self.settings.drag = None;
                self.settings.hover_swatch = None;
                settings_host_died = true;
            }
        }
        if settings_host_died {
            // The panel's enlarged canvas belongs to its host bar's own
            // requested state: re-assert the strip height now, or the
            // surviving surface keeps its grown input region over apps.
            self.sync_bar_geometry(self.popup_bar);
        }
        self.target_output = self.bars.first().and_then(|bar| bar.output.clone());
        if self.bars.is_empty() && exit_on_empty {
            // Last output gone: nothing left to render.
            self.exit_requested = true;
        }
    }

    /// Hit-test layout of the frame on screen for the active bar.
    fn active_layout(&self) -> Option<render::BarLayout> {
        self.bars
            .get(self.active_bar)
            .and_then(|bar| bar.layout.clone())
    }

    /// Toggles the control-center popout; the layer surface reconfigures
    /// to the popout canvas height (F7 S4: bar + calendar = 336px).
    /// exclusiveZone stays at the bar height so tiled windows never jump.
    fn set_popup_open(&mut self, open: bool) {
        if self.popup_open == open {
            return;
        }
        if open {
            // The panel and the popout share this surface: never both. Clear
            // the panel state without committing an intermediate height; the
            // popout height below is the final one.
            self.settings.open = false;
            self.settings.drag = None;
            self.settings.hover_swatch = None;
            // F10 (verifier advisory): the audio panel joins the same
            // exclusivity, same no-commit rule — the popout height below
            // is the final one. Verification: the artwork/card teardown
            // rides along (this path intentionally bypasses
            // close_audio_panel's surface work, not the state teardown).
            self.audio_panel_open = false;
            self.reset_panel_state();
        }
        self.popup_open = open;
        self.hover_button = None;
        if open {
            // The popout belongs to the bar under the pointer; later closes
            // (also event-driven ones) reconfigure that same surface. It must
            // render even if that bar was auto-hidden.
            self.popup_bar = self.active_bar;
            if let Some(bar) = self.bars.get_mut(self.popup_bar) {
                bar.auto_hidden = false;
                bar.revealed = false;
            }
        }
        let h = if open { render::BAR_HEIGHT_POPUP } else { self.bar_height };
        if open {
            if let Some(bar) = self.bars.get_mut(self.popup_bar) {
                bar.layer.set_size(0, h);
                // R3-2: track the request; the configure may lag it.
                if desktop::window::commit_checked(&bar.layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, h)) {
                    bar.requested.record_height(h);
                }
            }
        } else {
            // Verifier final block: the close lands height AND exclusive
            // zone together through the shared per-bar target.
            self.sync_bar_geometry(self.popup_bar);
            // Popout closed: its auto-hide suppression ends — re-evaluate so
            // a full-width focused window re-hides the bar immediately.
            self.refresh_auto_hidden(self.popup_bar);
            // F8 S1: the popout canvas grew the pool (336 px since the
            // calendar); release it exactly like the panel close does.
            self.schedule_pool_shrink_and_trim(self.popup_bar);
        }
    }

    /// Recomputes one bar's auto-hidden state from its output's focused
    /// window (F6 T2). Suppressed while the popout or the settings panel
    /// is open on that bar. Returns true when the state changed.
    fn update_auto_hidden(&mut self, idx: usize) -> bool {
        if !self.auto_hide_enabled {
            return false;
        }
        // A reveal expires 3s after the last pointer event on the bar: a
        // Leave lost mid-resize must not hold the bar open forever.
        let revealed = self.bars.get(idx).is_some_and(|bar| {
            bar.revealed
                && bar
                    .revealed_at
                    .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
        });
        // F9: the notification center suppresses auto-hide like the
        // popout and the panel do. F10: the audio panel joins the same
        // suppression.
        let suppressed = (self.popup_open
            || self.settings.open
            || self.center_open
            || self.audio_panel_open)
            && (self.popup_bar == idx || self.center_bar == idx || self.audio_panel_bar == idx);
        let want = if suppressed || revealed {
            false
        } else {
            let (output_name, bar_width) = match self.bars.get(idx) {
                Some(bar) => (bar.output_name.clone(), bar.width),
                None => return false,
            };
            // Focused window of this output's focused workspace.
            let tile_width = output_name
                .as_deref()
                .and_then(|name| {
                    self.workspaces
                        .iter()
                        .find(|ws| ws.output == name && ws.active)
                })
                .and_then(|ws| ws.active_window_id)
                .and_then(|id| self.windows.get(&id))
                .and_then(|win| win.layout.as_ref())
                .and_then(|l| l.tile_size)
                .map(|(w, _)| w);
            let workspace_width = match self.bars.get(idx).and_then(|bar| bar.output.as_ref()) {
                Some(output) => self
                    .output_state
                    .info(output)
                    .and_then(|info| info.logical_size)
                    .map(|(w, _)| w as f64)
                    .unwrap_or(bar_width as f64),
                None => bar_width as f64,
            };
            auto_hide_wanted(tile_width, workspace_width)
        };
        let changed = match self.bars.get(idx) {
            Some(bar) => bar.auto_hidden != want,
            None => false,
        };
        if changed {
            if let Some(bar) = self.bars.get_mut(idx) {
                bar.auto_hidden = want;
            }
        }
        changed
    }

    /// Applies the target surface height + exclusive zone for one bar from
    /// its current mode (settings panel, popout, hidden strip, normal).
    /// The decision reads the geometry we last requested (R3-2): a
    /// commit the compositor has not answered with a configure yet still
    /// counts as outstanding, so an open→close inside one round-trip
    /// restores instead of skipping.
    fn sync_bar_geometry(&mut self, idx: usize) {
        let mut apply: Option<(u32, i32)> = None;
        if let Some(bar) = self.bars.get(idx) {
            let target = bar_target(
                self.settings.open,
                self.popup_bar == idx,
                self.popup_open,
                self.popup_bar == idx,
                self.audio_panel_open,
                self.audio_panel_bar == idx,
                bar.auto_hidden,
                self.settings.output_bars.len(),
                self.bar_height,
            );
            // Verifier final block + R3-2: height AND exclusive zone are
            // ONE atomic decision against what we last requested — a
            // stale zone commits, and so does an enlargement request the
            // compositor has not answered yet (a close must restore it).
            if bar.requested.needs_commit(target) {
                apply = Some(target);
            }
        }
        if let Some((target, exclusive)) = apply {
            if let Some(bar) = self.bars.get_mut(idx) {
                // The one layer-surface rule: never commit a zero height
                // without top+bottom anchors. The bar is top-anchored, so a
                // degenerate target keeps the strip's last height instead
                // (nothing is sent at all).
                if desktop::window::layer_request(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, target)).is_some() {
                    bar.layer.set_size(0, target);
                    bar.layer.set_exclusive_zone(exclusive);
                    if desktop::window::commit_checked(&bar.layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, target)) {
                        // Record the request so the next decision compares both
                        // halves against it; bar.height stays with the configure.
                        bar.requested.record(target, exclusive);
                    }
                }
            }
        }
    }

    /// Recomputes + applies auto-hide for one bar; the configure callback
    /// redraws.
    fn refresh_auto_hidden(&mut self, idx: usize) {
        if self.update_auto_hidden(idx) {
            self.sync_bar_geometry(idx);
        }
    }

    /// Pointer entered the reveal strip: the bar shows regardless of the
    /// full-width rule until the pointer leaves again (F6 S3).
    fn reveal_bar(&mut self, idx: usize) {
        if let Some(bar) = self.bars.get_mut(idx) {
            bar.revealed = true;
            bar.revealed_at = Some(Instant::now());
        }
        self.refresh_auto_hidden(idx);
    }

    /// F15 T4: the rail target under a pointer press on a desktop strip,
    /// with the owning frame's index (T5 drawer presses drive that
    /// frame's state) and the frame's output name. The frame is resolved
    /// BY SURFACE IDENTITY per event — frames vanish (closed, output
    /// death) and are re-created between events, so a cached index could
    /// route a stale click into a retired surface or charge the wrong
    /// output. Only the rail strip routes here (the dashboard page's top
    /// strip resolves through [`Self::desktop_dashboard_hit`]); a failed
    /// strip still routes what its last drawn frame
    /// shows. `None` when no live frame owns the surface, the rail has
    /// not drawn yet, or the point misses every item (frame-border
    /// pixels stay inert).
    fn desktop_hit(
        &self,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) -> Option<(usize, Option<String>, render::rail::RailTarget)> {
        let (index, frame) = self
            .desktop_frames
            .iter()
            .enumerate()
            .find(|(_, frame)| frame.owns_surface(surface))?;
        if frame.surface_edge(surface) != Some(desktop::frame::Edge::Left) {
            return None;
        }
        // The rail surface's origin is the screen's top-left corner, so
        // the surface-local pointer position IS the rail-local hit point
        // (both logical px; the layout is rail-local logical too).
        let target = frame
            .rail_layout()?
            .hit_at(position.0 as f32, position.1 as f32)?
            .target
            .clone();
        Some((index, frame.output_name().map(str::to_string), target))
    }

    /// F15 T4: one rail press's real actions — the same ones the
    /// horizontal bar routes: workspace focus, SNI activate, mute
    /// toggles and the drawn player's play/pause. The drawer-bound
    /// targets open their desktop surfaces (Clock/Dashboard since T6;
    /// Status's controls drawer, Session and the notifications corner
    /// since T7); Layout stays reserved until compositor layout state
    /// exists.
    fn desktop_press(
        &mut self,
        index: usize,
        output_name: Option<String>,
        target: render::rail::RailTarget,
    ) {
        match target {
            render::rail::RailTarget::Workspace { index } => {
                // F7 S2's gate: the knob exists to disable click-switch.
                if !self.bar_config.theme.behavior.workspace_click_switch {
                    return;
                }
                match rail_workspace_focus(output_name.as_deref(), &self.workspaces, index) {
                    Some(focus) => enqueue_workspace_focus(focus),
                    None => {}
                }
            }
            render::rail::RailTarget::Tray { key } => {
                if let Some(request) = rail_tray_request(&self.tray_items, &key) {
                    let _ = self.tray_activator.send(request);
                }
            }
            render::rail::RailTarget::Audio { device } => {
                if let Some(command) = rail_mute_request(&self.audio_state, self.audio_mic_stale, device) {
                    if let Some(commands) = &self.audio_commands {
                        let _ = commands.send(command);
                    }
                    // The rail paints device state: one redraw now, the
                    // backend echo confirming (or correcting) later.
                    self.dirty_all();
                    self.draw_desktop();
                }
            }
            render::rail::RailTarget::Media { identity, owner, status, can_pause } => {
                if let Some(command) = rail_media_command(&identity, &owner, status, can_pause) {
                    if let Some(backend) = &self.media.backend {
                        // Explicit trait call: the seam IS the contract
                        // (inherent method resolution would bypass it).
                        MediaBackendHandle::send(backend, command);
                    }
                }
            }
            render::rail::RailTarget::Settings => {
                // F17 T2: the gear opens the settings panel on its own
                // surface — the entry that keeps the style switch two-way.
                self.open_desktop_settings(index);
            }
            render::rail::RailTarget::Battery | render::rail::RailTarget::PowerProfile => {
                // F18 T1: a press on the battery or power-profile slot
                // opens the power panel at that item — hover already
                // opens it; the press is the same box (the popout
                // routing's Open event, applied at the item's center).
                let Some(item) = self.desktop_frames[index]
                    .rail_layout()
                    .and_then(|rail| rail.items.iter().find(|candidate| candidate.target == target))
                else {
                    return;
                };
                let center = item.rect.1 + item.rect.3 / 2.0;
                let events = self.desktop_frames[index].route_popout_hit(Some(
                    desktop::popout::PopoutPointerHit::Rail(desktop::popout::Popout::Power),
                ));
                self.apply_popout_events(index, events, Some(center));
            }
            render::rail::RailTarget::Wifi => {
                // F18 T2 (S4): the Wi-Fi slot's press opens its panel
                // exactly like the power slots do (the same box rule).
                let Some(item) = self.desktop_frames[index]
                    .rail_layout()
                    .and_then(|rail| rail.items.iter().find(|candidate| candidate.target == target))
                else {
                    return;
                };
                let center = item.rect.1 + item.rect.3 / 2.0;
                let events = self.desktop_frames[index].route_popout_hit(Some(
                    desktop::popout::PopoutPointerHit::Rail(desktop::popout::Popout::Wifi),
                ));
                self.apply_popout_events(index, events, Some(center));
            }
            render::rail::RailTarget::Bluetooth => {
                // F18 T3 (S5): the Bluetooth slot's press opens its
                // panel exactly like the Wi-Fi slot does (the same box
                // rule); the scan reconcile follows the box's openness.
                let Some(item) = self.desktop_frames[index]
                    .rail_layout()
                    .and_then(|rail| rail.items.iter().find(|candidate| candidate.target == target))
                else {
                    return;
                };
                let center = item.rect.1 + item.rect.3 / 2.0;
                let events = self.desktop_frames[index].route_popout_hit(Some(
                    desktop::popout::PopoutPointerHit::Rail(desktop::popout::Popout::Bluetooth),
                ));
                self.apply_popout_events(index, events, Some(center));
                self.reconcile_bluetooth_scan();
            }
            render::rail::RailTarget::Clock
            | render::rail::RailTarget::Dashboard
            | render::rail::RailTarget::Layout
            | render::rail::RailTarget::Status
            | render::rail::RailTarget::Session
            | render::rail::RailTarget::ActiveWindow
            | render::rail::RailTarget::Launcher
            | render::rail::RailTarget::Notifications => {
                // F15 T5: the drawer-bound targets open (or dismiss)
                // their drawer now — no panel content yet, the drawer
                // frames and transitions are the T5 deliverable; the
                // rest stay reserved (Layout for T6's compositor state,
                // ActiveWindow's popout for T3's hover routing).
                if let Some(drawer) = rail_drawer_target(&target) {
                    self.desktop_drawer_press(index, drawer);
                }
            }
        }
    }

    /// F15 T5: one rail press on a drawer-opening target: an open drawer
    /// toggles closed (the dismissal), a closed one opens directly —
    /// modal, so hot edges stand down until it closes (the reference's
    /// `only()` through `open_direct`). F15 T7: opening the
    /// notifications drawer IS opening the notification center (the
    /// corner is the center) — the unseen badge resets, exactly the
    /// horizontal center's open rule.
    fn desktop_drawer_press(&mut self, index: usize, drawer: desktop::drawer::Drawer) {
        // F17 T2: mutual exclusivity — a drawer opening closes the desktop
        // settings panel (the panel's own open path closes the drawers).
        if self.settings.desktop_layout.is_some() {
            self.close_desktop_settings();
        }
        let now = self.desktop_now();
        let opened_launcher;
        {
            let Some(frame) = self.desktop_frames.get_mut(index) else {
                return;
            };
            let drawers = frame.drawers_mut();
            if drawers.is_open(drawer) {
                drawers.toggle(drawer, now);
            } else {
                drawers.open_direct(drawer, now);
                if drawer == desktop::drawer::Drawer::Notifications {
                    self.notif_unseen = 0;
                }
                // A launcher opened by click/logo is engaged from the first
                // instant: the outside-click catcher rides it (an untouched
                // hover peek never does).
                if drawer == desktop::drawer::Drawer::Launcher {
                    drawers.set_engaged(true);
                }
            }
            opened_launcher =
                drawer == desktop::drawer::Drawer::Launcher && drawers.is_open(drawer);
            // F16 T3: a direct open closes any popout (close_all) — the
            // routing memory goes with it, so hovering re-decides fresh.
            frame.reset_popout_routing();
        }
        if opened_launcher {
            // F16 T4 (S5): an opened launcher makes this output the ONE
            // owner; the drive closes any other output's launcher so two
            // strips can never hold Exclusive (defect 5 of L8).
            self.launcher_owner = Some(index);
        }
        self.apply_desktop_drawers();
    }

    /// F15 T6: the dashboard slot under a pointer press on a desktop
    /// strip — the top strip's PUBLISHED page layout (fail-closed: only
    /// a committed page draw routes). The frame is resolved BY SURFACE
    /// IDENTITY per event, the rail route's rule — frames vanish and are
    /// re-created between events. `None` off the top strip, before the
    /// first committed page draw, or outside every routable region.
    fn desktop_dashboard_hit(
        &self,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) -> Option<(usize, desktop::window::DashSlot)> {
        let (index, frame) = self
            .desktop_frames
            .iter()
            .enumerate()
            .find(|(_, frame)| frame.owns_surface(surface))?;
        let slot = frame.dashboard_slot_at(surface, position.0, position.1)?;
        Some((index, slot))
    }

    /// F15 T6: one dashboard page press: a changed tab repaints that
    /// output's frame only (a same-tab press repaints nothing), a
    /// transport press sends the capability-gated command to the exact
    /// drawn player (the backend echo and convergence read repaint
    /// through the model sweep), and a slider press starts the seek drag
    /// whose release commits. The rail's pause-only press is untouched:
    /// resume lives here, on the dashboard.
    fn desktop_dashboard_press(&mut self, index: usize, slot: desktop::window::DashSlot) {
        let Some(frame) = self.desktop_frames.get(index) else {
            return;
        };
        let current_tab = frame.dash_tab();
        let output_name = frame.output_name().map(str::to_string);
        let model = self.model_for_output(output_name.as_deref());
        match dash_press_decision(Some(slot), &model, current_tab) {
            DashPress::SwitchTab(tab) => {
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.set_dash_tab(tab);
                }
                // F17 T6 S8: the sampler follows the newly active tab (a
                // switch onto Performance starts it, off stops it).
                // F17 T12: the Dashboard tab's assets follow the same
                // switch (weather sync, avatar, bongo frames + pace).
                self.sync_stats_sampler();
                self.sync_dashboard_state();
                self.draw_desktop();
            }
            DashPress::Command(command) => {
                if let Some(backend) = &self.media.backend {
                    // Explicit trait call: the seam IS the contract
                    // (inherent method resolution would bypass it).
                    MediaBackendHandle::send(backend, command);
                }
                // One rule: the controls reflect the current player at
                // once; the backend's post-command convergence read
                // repaints again with the settled state.
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.mark_dirty();
                }
                self.draw_desktop();
            }
            DashPress::Seek { identity, owner, fraction } => {
                // Press starts the drag; motion steers it; the release
                // commits the final fraction (click and drag alike).
                let now = Instant::now();
                let step = self.slider_gesture.begin(f64::from(fraction), now);
                self.slider_edge = Some((index, desktop::frame::Edge::Top));
                self.dash_seek_drag = Some(DashSeekDrag {
                    frame: index,
                    identity,
                    owner,
                    fraction: step.value as f32,
                });
                self.slider_repaint(step);
            }
            DashPress::Inert | DashPress::Outside => {}
        }
    }

    /// F15 T7: the controls-page slot under a pointer press on a desktop
    /// strip — the PUBLISHED page layout (fail-closed: only a committed
    /// page draw routes). The frame is resolved BY SURFACE IDENTITY per
    /// event, the rail route's rule — frames vanish and are re-created
    /// between events. `None` off a panel's strip, before the first
    /// committed page draw, or outside every routable region. The rail
    /// and dashboard routes run first; this resolves only what they
    /// missed.
    fn desktop_panel_hit(
        &self,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) -> Option<(usize, desktop::window::PanelSlot)> {
        let (index, frame) = self
            .desktop_frames
            .iter()
            .enumerate()
            .find(|(_, frame)| frame.owns_surface(surface))?;
        let slot = frame.panel_slot_at(surface, position.0, position.1)?;
        Some((index, slot))
    }

    /// F17 T14: the toast card a press on this frame's top strip landed
    /// on — its notification id, off the PUBLISHED press layout.
    fn desktop_toast_hit(
        &self,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) -> Option<(usize, u32)> {
        let (index, frame) = self
            .desktop_frames
            .iter()
            .enumerate()
            .find(|(_, frame)| frame.owns_surface(surface))?;
        let id = frame.toast_at(surface, position.0, position.1)?;
        Some((index, id))
    }

    /// F17 T14: one toast press — a click anywhere on the card dismisses
    /// it (reason 2 through the daemon's path, the banner's exact rule).
    /// The mirror retracts at once so the corner answers without waiting
    /// for the bus; the echo's Hide consumes silently.
    fn desktop_toast_press(&mut self, _index: usize, id: u32) {
        if let Some(commands) = &self.notification_commands {
            let _ = commands.send(notifications::Command::Dismiss(id));
        }
        self.hide_toast(id);
    }

    /// F15 T7: one controls-page press. Every routed action goes through
    /// an EXISTING command path — the level presses and mute icons
    /// through the audio backend (the echo repaints through the model
    /// sweep, the rail mute press's rule), the switch through the
    /// daemon's SetDnd mirror, Clear and note dismisses through the F9
    /// center's history paths (the drawer bridge re-drives so the
    /// corner re-measures and re-plans over the changed center),
    /// brightness through the gamma rig's single write path, and
    /// session actions through `run_power_action`'s arms. Inert and
    /// outside presses do nothing.
    fn desktop_panel_press(&mut self, index: usize, slot: desktop::window::PanelSlot) {
        let output_name = self
            .desktop_frames
            .get(index)
            .and_then(|frame| frame.output_name().map(str::to_string));
        let model = self.model_for_output(output_name.as_deref());
        match panel_press_decision(Some(slot), &model) {
            PanelPress::Audio(command) => {
                if let Some(commands) = &self.audio_commands {
                    let _ = commands.send(command);
                }
                // The rail's mute press repaints now and trusts the echo;
                // the panel's presses do the same.
                self.dirty_all();
                self.draw_desktop();
            }
            PanelPress::Dnd(on) => {
                // The F9 S2 path: the shell's flag and the daemon mirror
                // move together; the corner repaints over the flip.
                self.set_notification_dnd(on);
                self.dirty_all();
                self.draw_desktop();
            }
            PanelPress::Clear => {
                // The F9 footer's path, verbatim: the history empties,
                // the unseen badge resets, and the drawer bridge re-drives
                // so the corner re-measures over the emptied center.
                self.notif_history.clear();
                self.notif_unseen = 0;
                self.drive_desktop_drawers();
            }
            PanelPress::DismissNote(row) => {
                // The F9 center's dismiss-by-index path, over the rows
                // the drawn page rendered; a row that already left the
                // history between draw and press consumes silently.
                if row < self.notif_history.len() {
                    self.notif_history.remove(row);
                }
                self.drive_desktop_drawers();
            }
            PanelPress::Brightness(value) => {
                // F13's single write path: the OSD, the live gamma push
                // and the shell's brightness field move together; the
                // redraw shows the groove's new fill.
                if self.store_brightness(value) {
                    self.dirty_all();
                    self.draw();
                }
            }
            PanelPress::Session(command) => {
                // `run_power_action`'s own arm — the popout's exact
                // power paths, never a new command surface.
                run_power_action(command.power_action());
            }
            PanelPress::Inert | PanelPress::Outside => {}
        }
    }

    /// F15 T8: one launcher page press. An entry launch hands the
    /// catalog's desktop path to the oh-launcher launch seam (`gio
    /// launch`, the F12 contract's bounded wait) and closes the drawer
    /// on success — the reference's run() dismisses its launcher. A
    /// failed launch degrades to a logged, inert press.
    fn desktop_launcher_press(&mut self, index: usize, slot: desktop::window::LauncherSlot) {
        let decision = launcher_press_decision(Some(slot), &launcher_catalog().entries);
        match decision {
            LauncherPress::Launch { desktop_path, .. } => {
                match launcher_launch::launch(&desktop_path) {
                    Ok(()) => self.desktop_drawer_press(index, desktop::drawer::Drawer::Launcher),
                    Err(err) => eprintln!("oh-shell launcher: gio launch failed: {err}"),
                }
            }
            LauncherPress::Action(id) => {
                if self.desktop_frames[index].launcher_activate_action(&id) {
                    self.sync_wallpaper_needs();
                    self.apply_desktop_drawers();
                }
            }
            LauncherPress::PickWallpaper { path } => self.desktop_wallpaper_picked(path, index),
            LauncherPress::Inert => {}
        }
    }

    /// A press on the launcher surface: a drawn row routes, a press inside
    /// the page changes nothing, and a press outside an ENGAGED launcher
    /// closes it and is consumed. An untouched hover peek never dismisses
    /// on an outside press (its input region does not even reach there).
    fn desktop_launcher_pointer_press(&mut self, position: (f64, f64)) {
        let Some(index) = self.launcher_owner else {
            return;
        };
        let Some(frame) = self.desktop_frames.get(index) else {
            return;
        };
        if !frame.drawers().is_open(desktop::drawer::Drawer::Launcher) {
            return;
        }
        let engaged = frame.launcher_engaged();
        let slot = frame.launcher_slot_at(position.0, position.1);
        let inside = frame.launcher_hole_contains(position.0, position.1);
        match desktop::launcher_surface::press_route(slot.is_some(), inside, engaged) {
            desktop::launcher_surface::PressRoute::Row => {
                if let Some(slot) = slot {
                    self.desktop_launcher_press(index, slot);
                }
            }
            desktop::launcher_surface::PressRoute::Inside => {
                // T10: the carousel's field clear button is an inside press
                // that means something: the query clears and the page falls
                // back to the app list (the reference `root.clear()`), the
                // drawer staying open exactly like any inside press.
                if self.desktop_launcher_clear_press(index, position) {
                    self.sync_wallpaper_needs();
                    self.apply_desktop_drawers();
                }
            }
            desktop::launcher_surface::PressRoute::Outside => {
                self.close_desktop_launcher(index);
            }
        }
    }

    /// T10: one press on the carousel's field clear button. `false` when
    /// the point misses the published button (the press stays the inert
    /// inside-press it always was).
    fn desktop_launcher_clear_press(&mut self, index: usize, position: (f64, f64)) -> bool {
        let Some(frame) = self.desktop_frames.get_mut(index) else {
            return false;
        };
        if !frame.launcher_clear_at(position.0, position.1) {
            return false;
        }
        frame.launcher_clear_query()
    }

    /// Closes one launcher directly and settles the surface in the same
    /// drive (the click-outside and Escape paths).
    fn close_desktop_launcher(&mut self, index: usize) {
        let now = self.desktop_now();
        if let Some(frame) = self.desktop_frames.get_mut(index) {
            frame
                .drawers_mut()
                .close_direct(desktop::drawer::Drawer::Launcher, now);
        }
        self.apply_desktop_drawers();
    }

    /// Pointer hover over the launcher page: a row under the pointer
    /// selects (the reference's StateLayer behavior; hover never engages
    /// the drawer) and the page repaints when the selection moved.
    fn desktop_launcher_hover(&mut self, position: (f64, f64)) {
        let Some(index) = self.launcher_owner else {
            return;
        };
        let border = self.bar_config.document.desktop.frame.border;
        let changed = self.desktop_frames[index].launcher_hover_row_at(
            position.0,
            position.1,
            border,
        );
        if changed {
            self.sync_wallpaper_needs();
            self.desktop_frames[index].mark_launcher_dirty();
            self.apply_desktop_drawers();
        }
    }

    /// Pointer motion on the launcher surface: the drawer router sees the
    /// output-space point exactly like a strip motion (a peek stays open
    /// while the pointer rides its page), then a launcher row under the
    /// pointer selects.
    fn desktop_launcher_motion(&mut self, position: (f64, f64)) {
        let Some(index) = self.launcher_owner else {
            return;
        };
        let desktop = &self.bar_config.document.desktop;
        let hit = self.desktop_frames[index]
            .drawer_hit_at(desktop, (position.0 as f32, position.1 as f32));
        let events = self.desktop_frames[index].route_drawer_hit(hit);
        self.apply_desktop_drawer_events(index, events);
        self.desktop_launcher_hover(position);
    }

    /// The pointer left the launcher surface: the routed drawer memory
    /// alone decides (an engaged launcher stays, an untouched peek arms its
    /// leave grace).
    fn desktop_launcher_leave(&mut self) {
        let Some(index) = self.launcher_owner else {
            return;
        };
        let events = self.desktop_frames[index].route_drawer_leave();
        self.apply_desktop_drawer_events(index, events);
    }

    /// F16 T5: the wheel over the open launcher walks the list (in the
    /// carousel, the path) through the same selection state the keys
    /// move; the decode window follows the new selection. S15b: the raw
    /// axis rides the frame's step accumulator — one step per notch, and
    /// touchpad pixel deltas accumulate instead of stepping per event.
    fn desktop_launcher_axis(&mut self, vertical: AxisScroll) {
        let Some(index) = self.launcher_owner else {
            return;
        };
        let border = self.bar_config.document.desktop.frame.border;
        if self.desktop_frames[index].launcher_axis(
            vertical.value120,
            vertical.absolute,
            border,
        ) {
            self.sync_wallpaper_needs();
            self.apply_desktop_drawers();
        }
    }

    /// F16 T4: one keyboard press routed to the launcher's typed state —
    /// the frame resolved by the KEYBOARD FOCUS surface (the compositor
    /// gave the bottom strip the keyboard while the drawer is open),
    /// fail-closed: no focused strip, no open drawer, no route. The
    /// outcomes map onto the existing paths: a mutation repaints (the
    /// drawer re-measures at the drive), Escape closes, Enter launches
    /// through the shared seam and closes on success.
    fn desktop_launcher_key(
        &mut self,
        keysym: smithay_client_toolkit::seat::keyboard::Keysym,
        utf8: Option<&str>,
        mods: desktop::launcher::LauncherMods,
    ) {
        // Keys reach the typed state only while the launcher surface has
        // the keyboard and its drawer is open (fail-closed: a stale focus
        // after an output death routes nothing).
        if self.launcher_focus.is_none() {
            return;
        }
        let Some(index) = self.launcher_owner else {
            self.launcher_focus = None;
            self.launcher_held_key = None;
            return;
        };
        if !self.desktop_frames.get(index).is_some_and(|frame| {
            frame.drawers().is_open(desktop::drawer::Drawer::Launcher)
        }) {
            return;
        }
        let border = self.bar_config.document.desktop.frame.border;
        let outcome = self.desktop_frames[index].launcher_key(border, keysym, utf8, mods);
        match outcome {
            desktop::launcher::LauncherKeyOutcome::Ignored => {}
            desktop::launcher::LauncherKeyOutcome::Changed => {
                self.sync_wallpaper_needs();
                self.apply_desktop_drawers();
            }
            desktop::launcher::LauncherKeyOutcome::Dismiss => {
                self.stop_launcher_repeat();
                let now = self.desktop_now();
                self.desktop_frames[index]
                    .drawers_mut()
                    .close_direct(desktop::drawer::Drawer::Launcher, now);
                self.apply_desktop_drawers();
            }
            desktop::launcher::LauncherKeyOutcome::Launch { desktop_path } => {
                match launcher_launch::launch(&desktop_path) {
                    Ok(()) => {
                        self.stop_launcher_repeat();
                        let now = self.desktop_now();
                        self.desktop_frames[index]
                            .drawers_mut()
                            .close_direct(desktop::drawer::Drawer::Launcher, now);
                        self.apply_desktop_drawers();
                    }
                    Err(err) => eprintln!("oh-shell launcher: gio launch failed: {err}"),
                }
            }
            desktop::launcher::LauncherKeyOutcome::PickWallpaper { path } => {
                self.stop_launcher_repeat();
                self.desktop_wallpaper_picked(path, index);
            }
        }
    }

    /// F16 T5 (S6): the user picked a wallpaper (Enter in the carousel,
    /// or a thumbnail press). The drawer closes like a launch — the
    /// reference's own rule — and the pin flow runs OFF the event loop;
    /// the derived theme lands with the Picked event through the SAME
    /// config-token writer the settings theme gallery uses.
    fn desktop_wallpaper_picked(&mut self, path: PathBuf, index: usize) {
        let now = self.desktop_now();
        self.desktop_frames[index]
            .drawers_mut()
            .close_direct(desktop::drawer::Drawer::Launcher, now);
        self.apply_desktop_drawers();
        // The pick captures the current theme intent: a manual theme change
        // (or a newer pick) made while matugen runs bumps it, and the late
        // palette is then dropped instead of overwriting the newer intent.
        let theme = self.settings_config_path().map(|path| {
            use std::sync::atomic::Ordering;
            let generation = self.wallpaper_intent.fetch_add(1, Ordering::SeqCst) + 1;
            desktop::wallpaper::ThemeWrite {
                generation,
                config_file: PathBuf::from(path),
            }
        });
        self.wallpaper_worker.request(desktop::wallpaper::WallpaperTask::Pick {
            path,
            derive_theme: true,
            theme,
        });
    }

    /// F16 T5: one wallpaper worker event, on the loop thread. Scans and
    /// thumbnails feed the frames whose carousel is open (idle frames
    /// ignore — a closed drawer's cache is empty by contract); a pick
    /// report applies its derived theme when matugen delivered one.
    fn handle_wallpaper_event(&mut self, event: desktop::wallpaper::WallpaperEvent) {
        if !self.desktop_enabled() {
            return;
        }
        match event {
            desktop::wallpaper::WallpaperEvent::Scanned { dir, paths } => {
                let mut changed = false;
                for index in 0..self.desktop_frames.len() {
                    if self.desktop_frames[index].launcher_take_scan(&dir, &paths) {
                        changed = true;
                    }
                }
                if changed {
                    self.sync_wallpaper_needs();
                    // The scan engages the carousel: the launcher surface
                    // re-measures, widens and repaints in the same drive.
                    self.apply_desktop_drawers();
                }
            }
            desktop::wallpaper::WallpaperEvent::Thumb { path, thumb } => {
                let mut changed = false;
                for index in 0..self.desktop_frames.len() {
                    // Arc clones per frame: cheap, and every open carousel
                    // keeps its own cache entry.
                    if self.desktop_frames[index]
                        .launcher_accept_thumb(path.clone(), thumb.clone())
                    {
                        changed = true;
                    }
                }
                if changed {
                    self.sync_wallpaper_needs();
                    // A landed thumb redraws the page.
                    self.apply_desktop_drawers();
                }
            }
            desktop::wallpaper::WallpaperEvent::Picked(report) => {
                // The worker already did the file IO (atomic, evaluated and
                // generation-checked); the evaluated config follows in its
                // own event, so the loop never reads the file.
                if report.theme_written {
                    self.refresh_settings_view();
                    self.redraw_bar();
                }
            }
            desktop::wallpaper::WallpaperEvent::ThemeApplied { generation, config } => {
                // A watched file reloads through the F3 watcher; an unwatched
                // one applies the worker's already-evaluated config here. The
                // event may have waited in the queue: a newer intent (a manual
                // theme or a newer pick) already wins.
                let current = self
                    .wallpaper_intent
                    .load(std::sync::atomic::Ordering::SeqCst);
                if theme_applied_action(generation, current) {
                    self.apply_config(*config);
                }
            }
        }
    }

    /// F16 T5: keeps every open carousel fed — the one scan request per
    /// drawer session (the resolved dir: the configured one, else the
    /// S26 default with its Pictures fallback) and the bounded decode
    /// window around the selection.
    fn sync_wallpaper_needs(&mut self) {
        let configured = self.bar_config.document.desktop.launcher.wallpapers_dir.clone();
        let dir = desktop::wallpaper::wallpapers_dir(configured.as_deref());
        for index in 0..self.desktop_frames.len() {
            if let Some(scan_dir) = dir.as_ref() {
                if self.desktop_frames[index].launcher_wants_scan(scan_dir) {
                    self.wallpaper_worker.request(desktop::wallpaper::WallpaperTask::Scan {
                        dir: scan_dir.clone(),
                        origin: index,
                    });
                    self.desktop_frames[index].launcher_scan_requested(scan_dir);
                }
            }
            for path in self.desktop_frames[index].launcher_missing_thumbs() {
                self.wallpaper_worker.request(desktop::wallpaper::WallpaperTask::Thumb {
                    path,
                    origin: index,
                });
            }
        }
    }

    /// F16 T4 (S5): registers the seat keyboard (with client-side repeat)
    /// exactly once. The repeat source needs the event loop's handle, so a
    /// capability that arrives before the loop exists is REMEMBERED and
    /// registered later by [`Self::register_pending_keyboard`] — the
    /// pre-fix code skipped it forever and the Exclusive grab then received
    /// no key or Escape at all (defect 1 of the L8 review).
    fn ensure_keyboard(&mut self, qh: &QueueHandle<Self>, seat: &wl_seat::WlSeat) {
        match keyboard_capability_plan(true, self.keyboard.is_some(), self.loop_handle.is_some()) {
            KeyboardCapability::Ignore => return,
            KeyboardCapability::Remember => {
                self.keyboard_pending = Some(seat.clone());
                return;
            }
            KeyboardCapability::Register => {}
        }
        self.keyboard_pending = None;
        let handle = self
            .loop_handle
            .clone()
            .expect("Register implies the loop handle exists");
        match self.seat_state.get_keyboard_with_repeat(
            qh,
            seat,
            None,
            handle,
            Box::new(|state: &mut Shell, _keyboard, event| {
                state.launcher_repeat_key(&event)
            }),
        ) {
            Ok(keyboard) => self.keyboard = Some(keyboard),
            Err(err) => eprintln!("oh-shell: cannot create the keyboard: {err}"),
        }
    }

    /// F16 T4 (S5): retries a keyboard capability remembered before the
    /// event loop existed. Called once the loop handle is set.
    fn register_pending_keyboard(&mut self, qh: &QueueHandle<Self>) {
        if let Some(seat) = self.keyboard_pending.clone() {
            self.ensure_keyboard(qh, &seat);
        }
    }

    /// F16 T4 (S5): forgets the held key so a repeat synthesized after a
    /// close (or a capability removal) acts on nothing even before the
    /// compositor's leave/release stops SCTK's own repeat timer.
    fn stop_launcher_repeat(&mut self) {
        self.launcher_held_key = None;
    }

    /// F16 T4: one synthesized repeat of an already-held key through the
    /// shared policy; text is recovered from the held-key snapshot (SCTK
    /// computes utf8 only for real presses, and synthesized repeats
    /// arrive without it — the oh-launcher window's convention). A
    /// blocked repeat (double activation/dismiss, modifier combos) acts
    /// on nothing and repaints nothing.
    fn launcher_repeat_key(&mut self, event: &KeyEvent) {
        // Only the held key repeats: a cleared snapshot (close, focus loss,
        // capability removal) turns every late synthesized repeat into a
        // no-op, even before the compositor's leave/release stops the timer.
        let Some(held) = self
            .launcher_held_key
            .as_ref()
            .filter(|held| repeat_belongs_to_held_key(Some(held.raw_code), event.raw_code))
        else {
            return;
        };
        let utf8 = event.utf8.clone().or_else(|| held.utf8.clone());
        let mods = self.launcher_mods;
        if !desktop::launcher::LauncherInput::repeatable(event.keysym, utf8.as_deref(), mods) {
            return;
        }
        self.desktop_launcher_key(event.keysym, utf8.as_deref(), mods);
    }

    /// F16 S7: the OSD panel's slider under a press on a desktop strip —
    /// the frame resolved by surface identity (every desktop route's
    /// rule), `None` when the panel's page is not the one shown (the
    /// session page owns the strip then, and its own routes run).
    /// F16 T3: the popout slot under a pointer press on a desktop strip
    /// — the PUBLISHED page layout (fail-closed: only a committed popout
    /// draw routes). The frame is resolved BY SURFACE IDENTITY per event.
    fn desktop_popout_hit(
        &self,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) -> Option<(usize, desktop::window::PopoutSlot)> {
        let (index, frame) = self
            .desktop_frames
            .iter()
            .enumerate()
            .find(|(_, frame)| frame.owns_surface(surface))?;
        let slot = frame.popout_slot_at(surface, position.0, position.1)?;
        Some((index, slot))
    }

    /// F16 T3: one popout page press — every routed action goes through
    /// an EXISTING command path (the audio backend's default-device
    /// switch, the DBusMenu worker's click, the shared AudioDrag), the
    /// rail mute press's rule. The popout stays open across a device
    /// switch (the reference radio rows); a triggered menu item closes
    /// it (the reference TrayMenu's own rule).
    fn desktop_popout_press(&mut self, index: usize, slot: desktop::window::PopoutSlot) {
        let tree = self.desktop_frames.get(index).and_then(|frame| frame.tray_menu_tree());
        match popout_press_decision(Some(slot), tree.as_ref()) {
            PopoutPress::Device { device, name } => {
                let command = match device {
                    audio::Device::Output => audio::AudioCommand::SetDefaultSink(name),
                    audio::Device::Mic => audio::AudioCommand::SetDefaultSource(name),
                };
                if let Some(commands) = &self.audio_commands {
                    let _ = commands.send(command);
                }
                // The popout and the rail paint device state: one redraw
                // now, the backend echo confirming (or correcting) later.
                self.dirty_all();
                self.draw_desktop();
            }
            PopoutPress::Profile { name } => {
                // F18 T1 (S3): the row press switches the profile
                // through the command worker; the daemon's own
                // PropertiesChanged echo (the same path external
                // changes ride) repaints the pill and the rows. The
                // popout stays open, the radio rows' rule.
                if let Some(command) = power_profile_switch(&self.power_profiles, &name) {
                    if let Some(commands) = &self.power_commands {
                        let _ = commands.send(command);
                    }
                }
            }
            PopoutPress::Volume { fraction } => {
                // A press inside the box is hover evidence: the popout's
                // leave grace cannot fire mid-drag while routing is frozen.
                let drawer_now = self.desktop_now();
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.drawers_mut().popout_hover(true, drawer_now);
                }
                let output_name = self
                    .desktop_frames
                    .get(index)
                    .and_then(|frame| frame.output_name().map(str::to_string));
                let output_available = self
                    .model_for_output(output_name.as_deref())
                    .audio
                    .output
                    .available;
                if output_available {
                    // The shared machine: live preview + paced tagged
                    // writes; the release/leave commit guarantees the
                    // final value (the OSD press's rule).
                    let now = Instant::now();
                    let (step, command) = volume_slider_press(
                        &mut self.audio_drag,
                        &mut self.slider_gesture,
                        fraction,
                        now,
                    );
                    self.slider_edge = Some((index, desktop::frame::Edge::Left));
                    self.send_drag_write(command);
                    self.popout_drag = Some(PopoutDrag { frame: index });
                    self.slider_repaint(step);
                }
            }
            PopoutPress::MenuClick { id } => {
                self.menu_worker.click(id);
                // The reference TrayMenu closes on a triggered leaf.
                let now = self.desktop_now();
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.drawers_mut().close_popout(now);
                }
                self.apply_desktop_drawers();
            }
            PopoutPress::MenuSubmenu { id } => {
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.push_tray_menu_path(id);
                }
                self.draw_desktop();
            }
            PopoutPress::MenuBack => {
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.pop_tray_menu_path();
                }
                self.draw_desktop();
            }
            PopoutPress::WifiToggle => {
                // F18 T2 (S4): the radio switch through the command
                // worker; NM's PropertiesChanged echo repaints the pill
                // and the row (never optimistic UI).
                if let Some(state) = &self.wifi {
                    if let Some(commands) = &self.wifi_commands {
                        let _ = commands.send(wifi::WifiCommand::SetEnabled(!state.enabled));
                    }
                }
            }
            PopoutPress::WifiRow { ssid_bytes } => {
                self.wifi_row_press(WifiEntryHost::Frame(index), &ssid_bytes);
            }
            PopoutPress::BluetoothToggle => {
                // F18 T3 (S5): the radio switch through the command
                // worker; BlueZ's PropertiesChanged echo repaints the
                // pill and the row (never optimistic UI).
                if let Some(state) = &self.bluetooth {
                    if let Some(commands) = &self.bluetooth_commands {
                        let _ = commands.send(bluetooth::BtCommand::SetPowered(!state.powered));
                    }
                }
            }
            PopoutPress::BluetoothRow { path } => {
                self.bluetooth_row_press(&path);
            }
            PopoutPress::WifiEntrySubmit => {
                self.wifi_entry_submit();
            }
            PopoutPress::WifiEntryCancel => {
                // Cancel keeps the panel open (the list returns) but
                // releases the keyboard and drops the typed buffer.
                self.wifi_entry_end();
                self.dirty_all();
                if !self.any_frame_pending() {
                    self.draw();
                }
            }
            PopoutPress::Inert => {}
        }
    }

    /// F18 T3 (S5): one device row's press — the pure decision applies
    /// here: connected disconnects, paired connects, unpaired pairs
    /// (through the shell's NoInputNoOutput agent; PIN/passkey devices
    /// fail with the panel's "not supported" wording). The row is
    /// resolved by OBJECT PATH, never the display label.
    fn bluetooth_row_press(&mut self, path: &str) {
        let Some(state) = &self.bluetooth else {
            return;
        };
        let Some(device) = state.devices.iter().find(|device| device.path == path) else {
            return;
        };
        let command = match bluetooth::row_action(device) {
            bluetooth::RowAction::Disconnect { path, address } => {
                bluetooth::BtCommand::Disconnect { path, address }
            }
            bluetooth::RowAction::Connect { path, address } => {
                self.bluetooth_attempt = None;
                bluetooth::BtCommand::Connect { path, address }
            }
            bluetooth::RowAction::Pair { path, address } => {
                self.bluetooth_attempt = None;
                bluetooth::BtCommand::Pair { path, address }
            }
            bluetooth::RowAction::Nothing => return,
        };
        if let Some(commands) = &self.bluetooth_commands {
            let _ = commands.send(command);
        }
        self.dirty_all();
        if !self.any_frame_pending() {
            self.draw();
        }
    }

    /// F18 T2 (S4): one network row's press — the pure decision applies
    /// here: disconnect/saved/open write through the command worker;
    /// a secured NEW network opens the password entry instead: the
    /// owning surface takes the keyboard EXCLUSIVE (the launcher's grab
    /// rule — the compositor hands focus at once, no second click), and
    /// the page switches to the masked entry view. F18 T5 (S6): the
    /// owner is the entry host — a frame strip (the popout path) or a
    /// classic bar surface (the status-panel path).
    fn wifi_row_press(&mut self, host: WifiEntryHost, ssid_bytes: &[u8]) {
        match wifi_row_decision(&self.wifi, ssid_bytes) {
            WifiRowAction::Disconnect { device } => {
                if let Some(commands) = &self.wifi_commands {
                    let _ = commands.send(wifi::WifiCommand::Disconnect { device });
                }
            }
            WifiRowAction::Connect { ssid, ap, device, saved_path } => {
                self.wifi_attempt = None;
                if let Some(commands) = &self.wifi_commands {
                    let _ = commands.send(wifi::WifiCommand::Connect { ssid, ap, device, saved_path });
                }
                self.dirty_all();
                if !self.any_frame_pending() {
                    self.draw();
                }
            }
            WifiRowAction::OpenEntry { ssid, ssid_bytes, ap, device, sae } => {
                // One entry at a time: an older one ends first (its
                // keyboard and pin with it; its buffer drops).
                if self.wifi_entry.is_some() {
                    self.wifi_entry_end();
                }
                self.wifi_attempt = None;
                self.wifi_entry = Some((host, desktop::wifi::WifiEntry::new(ssid, ssid_bytes, ap, device, sae)));
                match host {
                    WifiEntryHost::Frame(index) => {
                        if let Some(frame) = self.desktop_frames.get_mut(index) {
                            frame.drawers_mut().set_popout_pinned(true);
                            frame.set_strip_keyboard_interactivity(
                                desktop::frame::Edge::Left,
                                KeyboardInteractivity::Exclusive,
                            );
                        }
                    }
                    WifiEntryHost::Bar(index) => {
                        // The classic bar grabs the keyboard on its own
                        // layer surface; the height re-syncs too — the
                        // entry page is a different size than the list
                        // (the popout size lesson).
                        if let Some(bar) = self.bars.get_mut(index) {
                            bar.auto_hidden = false;
                            bar.revealed = false;
                            bar.layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
                        }
                        self.set_status_panel_surface_height();
                    }
                }
                self.dirty_all();
                if !self.any_frame_pending() {
                    self.draw();
                }
            }
            WifiRowAction::Nothing => {}
        }
    }

    /// F18 T2 (S4): the entry's submit (the row press or Enter). The
    /// password's ONLY copy moves into the D-Bus command body here —
    /// the entry state (and the buffer) drop right after the send.
    fn wifi_entry_submit(&mut self) {
        // Capture the frame index BEFORE the take: the release below
        // must run even though the entry is no longer tracked (the
        // old guarded cleanup never ran after a submit, leaving the
        // keyboard grabbed forever).
        let Some((index, mut entry)) = self.wifi_entry.take() else {
            return;
        };
        let password = entry.take_password();
        self.wifi_entry_release(index);
        self.wifi_attempt = None;
        if let Some(commands) = &self.wifi_commands {
            let _ = commands.send(wifi::WifiCommand::ConnectWithPassword {
                ssid: entry.ssid_bytes.clone(),
                ap: entry.ap.clone(),
                device: entry.device.clone(),
                sae: entry.sae,
                password,
            });
        }
        self.dirty_all();
        if !self.any_frame_pending() {
            self.draw();
        }
    }

    /// F18 T2 (S4): one key event for the open password entry — the
    /// launcher's routing shape: only while the entry owns the
    /// keyboard (the tracked focus surface) and the entry is open.
    /// Escape cancels AND closes the whole panel (the S4 ask: close
    /// with Escape and give focus back).
    fn wifi_key(
        &mut self,
        keysym: smithay_client_toolkit::seat::keyboard::Keysym,
        utf8: Option<&str>,
        mods: desktop::wifi::WifiMods,
    ) {
        let Some((_index, entry)) = self.wifi_entry.as_mut() else {
            return;
        };
        match entry.key(keysym, utf8, mods) {
            desktop::wifi::EntryKeyOutcome::Ignored => {}
            desktop::wifi::EntryKeyOutcome::Changed => {
                // The mask changed: the model rebuilds (the entry's
                // dot count rides it) and the strip repaints.
                self.dirty_all();
                if !self.any_frame_pending() {
                    self.draw();
                }
            }
            desktop::wifi::EntryKeyOutcome::Submit => {
                self.wifi_entry_submit();
            }
            desktop::wifi::EntryKeyOutcome::Cancel => {
                // Escape closes the panel entirely and hands the
                // keyboard back (wifi_entry_end unpins + releases).
                let host = self.wifi_entry.as_ref().map(|(host, _)| *host);
                self.wifi_entry_end();
                match host {
                    Some(WifiEntryHost::Bar(_)) => {
                        // F18 T5 (S6): Escape closes the whole panel.
                        self.close_status_panel();
                    }
                    Some(WifiEntryHost::Frame(index)) => {
                        let now = self.desktop_now();
                        if let Some(frame) = self.desktop_frames.get_mut(index) {
                            frame.drawers_mut().close_popout(now);
                        }
                        self.apply_desktop_drawers();
                    }
                    None => {}
                }
            }
        }
    }

    /// F16 T3: steers an in-flight popout volume drag from pointer motion
    /// on a desktop strip. Returns whether a drag consumed the event —
    /// the caller then freezes the drawer and popout routing, so the box
    /// stays open while the pointer strays outside it.
    fn desktop_popout_drag_motion(&mut self, surface: &wl_surface::WlSurface, position: (f64, f64)) -> bool {
        let Some(drag) = self.popout_drag else {
            return false;
        };
        let Some(frame) = self.desktop_frames.get(drag.frame) else {
            self.desktop_popout_drag_release();
            return false;
        };
        let Some(fraction) = frame.popout_steering_fraction(surface, position.0, position.1) else {
            // A vanished page finishes the drag (the implicit grab keeps
            // the events arriving on the pressed surface, so this only
            // happens when the popout really closed).
            self.desktop_popout_drag_release();
            return true;
        };
        // T2 S3's machine: live preview + paced tagged writes; the
        // release/leave commit guarantees the final value.
        let now = Instant::now();
        let (step, command) = volume_slider_motion(
            &mut self.audio_drag,
            &mut self.slider_gesture,
            fraction,
            now,
        );
        if let Some(command) = command {
            self.send_drag_write(command);
        }
        self.slider_repaint(step);
        true
    }

    /// F16 T3: the popout drag's release — wherever the pointer is (a
    /// release outside the box commits the same as one inside it), the
    /// F13 settle rules own the commit. Consuming a finished latch is a
    /// no-op.
    fn desktop_popout_drag_release(&mut self) {
        if self.popout_drag.take().is_some() {
            let command = volume_slider_release(
                &mut self.audio_drag,
                &mut self.slider_gesture,
                &self.audio_state.output,
            );
            if let Some(command) = command {
                self.send_drag_write(command);
            }
            self.slider_finish_paint();
        }
    }

    /// F16 S15: steers an in-flight dashboard seek drag from pointer
    /// motion on the top strip. Returns whether a drag consumed the
    /// event (the caller then freezes the drawer routing). The fraction
    /// is clamped to the published groove, so a drag that strays still
    /// lands on its ends.
    fn desktop_dash_drag_motion(
        &mut self,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) -> bool {
        let Some(drag) = self.dash_seek_drag.as_ref() else {
            return false;
        };
        let Some(frame) = self.desktop_frames.get(drag.frame) else {
            self.dash_seek_drag = None;
            self.slider_gesture.release();
            self.slider_finish_paint();
            return false;
        };
        match frame.dash_steering_fraction(surface, position.0) {
            Some(fraction) => {
                let now = Instant::now();
                let step = self.slider_gesture.motion(f64::from(fraction), now);
                if let Some(drag) = self.dash_seek_drag.as_mut() {
                    drag.fraction = step.value as f32;
                }
                self.slider_repaint(step);
                true
            }
            // A vanished page finishes the drag: nothing left to commit.
            None => {
                self.dash_seek_drag = None;
                self.slider_gesture.release();
                self.slider_finish_paint();
                true
            }
        }
    }

    /// F16 S15: the seek drag's release (or leave) commits the final
    /// fraction to the exact player the groove was drawn for. Click and
    /// drag are one path: a press with no motion commits the press value.
    fn desktop_dash_drag_release(&mut self) {
        let Some(drag) = self.dash_seek_drag.take() else {
            return;
        };
        let output_name = self
            .desktop_frames
            .get(drag.frame)
            .and_then(|frame| frame.output_name().map(str::to_string));
        let model = self.model_for_output(output_name.as_deref());
        // Never retarget: the drawn player or nothing.
        let player = model
            .media
            .iter()
            .find(|player| player.identity == drag.identity && player.owner == drag.owner);
        if let Some(command) = player.and_then(|player| render::dashboard::seek_command(player, drag.fraction)) {
            if let Some(backend) = &self.media.backend {
                MediaBackendHandle::send(backend, command);
            }
        }
        // The final gesture paint happens even when nothing was committed.
        self.slider_gesture.release();
        self.slider_finish_paint();
    }

    /// F17 T6 S8: whether any output shows the dashboard drawer with the
    /// Performance tab active.
    fn performance_tab_visible(&self) -> bool {
        self.desktop_frames.iter().any(|frame| {
            frame.drawers().is_open(desktop::drawer::Drawer::Dashboard)
                && frame.dash_tab() == render::dashboard::DashTab::Performance
        })
    }

    /// F17 T12: whether any output shows the drawer with the Dashboard
    /// tab active (weather sync, avatar/bongo assets, bongo pace).
    fn dashboard_tab_visible(&self) -> bool {
        self.desktop_frames.iter().any(|frame| {
            frame.drawers().is_open(desktop::drawer::Drawer::Dashboard)
                && frame.dash_tab() == render::dashboard::DashTab::Dashboard
        })
    }

    /// F17 T12: the stats sampler serves both tabs that draw live
    /// machine data — Performance's dials AND the Dashboard tab's
    /// resource bars — so it runs while either shows.
    fn stats_tab_visible(&self) -> bool {
        self.performance_tab_visible() || self.dashboard_tab_visible()
    }

    /// F17 T6 S8: starts the sampler when a stats tab shows and stops it
    /// (dropping the handle joins the thread) when the last one hides.
    /// The UI only ever reads the latest sample off the handle — the
    /// sampling itself lives on the sampler's thread.
    fn sync_stats_sampler(&mut self) {
        if self.stats_tab_visible() {
            if self.stats_sampler.is_none() {
                self.stats_sampler = Some(stats::Sampler::start());
            }
        } else {
            self.stats_sampler = None;
        }
    }

    /// F17 T12: the Dashboard tab's lazy assets, all through this one
    /// sync point (the same choke point as the sampler):
    ///
    /// * the weather fetch — only while a Dashboard tab is visible, the
    ///   card is enabled, the city resolves, the cache is stale and no
    ///   fetch is in flight;
    /// * the avatar — one bounded worker read of `~/.face` while none
    ///   is loaded (a missing face answers None once per open, and no
    ///   file IO ever runs on the UI thread);
    /// * the bongo frames — decoded from the embedded asset every time
    ///   a Dashboard tab opens with the toggle on (the 7 KB stream
    ///   decodes in ~1 ms; the frames live for the drawer's lifetime
    ///   and the next open re-decodes them);
    /// * the bongo pace timer — armed only while the tab is visible AND
    ///   media is playing.
    ///
    /// A closed dashboard drops the avatar, the frames and the pace
    /// (memory freed on close) and resets the per-open request latches
    /// (the avatar worker, the bongo decode — the session-wide
    /// decode-failure log line survives); the weather cache survives
    /// with its TTL.
    fn sync_dashboard_state(&mut self) {
        if !self.dashboard_open() {
            // Freed on close: no drawer, no decoded pixels, no timer, and
            // the request latches reset for the next open.
            self.latches.closed();
            self.avatar = None;
            self.bongo_frames = None;
            self.bongo_frame = 0;
            self.disarm_bongo_pace();
            return;
        }
        if self.dashboard_tab_visible() {
            self.sync_weather();
            let home_ready = std::env::var_os("HOME").is_some();
            if self.latches.avatar_request(
                self.avatar.is_some(),
                self.avatar_feed.is_some(),
                home_ready,
            ) {
                // The latch only set because the feed and HOME both exist.
                let home =
                    std::path::PathBuf::from(std::env::var_os("HOME").expect("latch-checked"));
                let feed = self.avatar_feed.clone().expect("latch-checked");
                sysinfo::spawn_avatar_load(home, feed);
            }
            if self.latches.bongo_decode(
                self.bar_config.document.dashboard.bongo_cat,
                self.bongo_frames.is_some(),
            ) {
                match crate::gif::decode(crate::gif::BONGO_ASSET) {
                    Ok(gif) => {
                        let frames: Vec<tiny_skia::Pixmap> = gif
                            .frames
                            .into_iter()
                            .map(|frame| frame.pixmap)
                            .collect();
                        self.bongo_frame = 0;
                        self.bongo_frames = Some(std::sync::Arc::from(frames.into_boxed_slice()));
                    }
                    Err(err) => {
                        // One line per session: the card keeps the seal.
                        if self.latches.log_decode_failure() {
                            eprintln!(
                                "oh-shell: bongo asset undecodable ({err}) — the media card keeps its seal"
                            );
                        }
                    }
                }
            }
        }
        self.sync_bongo_pace();
    }

    /// F17 T12: the weather fetch gate (see [`Self::sync_dashboard_state`]).
    fn sync_weather(&mut self) {
        let dashboard_cfg = &self.bar_config.document.dashboard;
        if !dashboard_cfg.weather {
            return; // disabled = no network at all, by construction
        }
        let city = dashboard_cfg
            .weather_city
            .clone()
            .or_else(crate::weather::default_city);
        let Some(city) = city else {
            return; // no configured city, none derivable: the placeholder stays
        };
        // A config change invalidates the cache even inside its TTL.
        if self.weather_city_used.as_deref() != Some(city.as_str()) {
            self.weather_cache = None;
            self.weather_fetched_at = None;
        }
        let fresh = self
            .weather_fetched_at
            .is_some_and(|at| at.elapsed() < crate::weather::CACHE_TTL);
        if fresh || self.weather_inflight.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Some(feed) = self.weather_feed.clone() else {
            return; // loop not up yet; the next draw syncs again
        };
        self.weather_city_used = Some(city.clone());
        self.weather_inflight
            .store(true, std::sync::atomic::Ordering::Relaxed);
        crate::weather::spawn_lookup(feed, city, std::sync::Arc::clone(&self.weather_inflight));
    }

    /// F17 T12: one weather worker event — cache it (success) or log the
    /// failure once per distinct reason (both mark the open card dirty).
    fn handle_weather_event(&mut self, event: weather::WeatherEvent) {
        match event {
            weather::WeatherEvent::Loaded(snapshot) => {
                self.weather_last_failure = None;
                self.weather_cache = Some(snapshot);
            }
            weather::WeatherEvent::Failed(reason) => {
                if self.weather_last_failure.as_deref() != Some(reason.as_str()) {
                    self.weather_last_failure = Some(reason.clone());
                    eprintln!("oh-shell: weather unavailable ({reason}) — the card shows its placeholder");
                }
            }
        }
        if self.dashboard_tab_visible() {
            self.dirty_all();
            self.draw();
        }
    }

    /// F17 T12: the avatar worker answered. A `None` (no `.face`, bad
    /// decode) is remembered as an unavailing Some-empty marker so the
    /// next dashboard open retries exactly once — not per frame.
    fn handle_avatar_loaded(&mut self, pixmap: Option<tiny_skia::Pixmap>) {
        self.avatar = pixmap.map(std::sync::Arc::new);
        if self.dashboard_tab_visible() {
            self.dirty_all();
            self.draw();
        }
    }

    /// F17 T12: the bongo pace's wanted state — the tab visible, the
    /// toggle on, frames decoded and a displayed player PLAYING.
    fn bongo_wanted(&self) -> bool {
        self.dashboard_tab_visible()
            && self.bar_config.document.dashboard.bongo_cat
            && self.bongo_frames.is_some()
            && media_panel::panel_player(&self.media.players)
                .is_some_and(|player| player.status == media::PlaybackStatus::Playing)
    }

    /// F17 T12: keeps exactly one pace timer alive while the bongo is
    /// wanted and none while it is not (the visualizer pace's rule: no
    /// idle wakes, no timer while hidden or paused).
    fn sync_bongo_pace(&mut self) {
        if self.bongo_wanted() {
            if self.bongo_pace.is_none() {
                self.arm_bongo_pace();
            }
        } else {
            self.disarm_bongo_pace();
        }
    }

    fn disarm_bongo_pace(&mut self) {
        if let Some(token) = self.bongo_pace.take() {
            if let Some(handle) = &self.loop_handle {
                handle.remove(token);
            }
        }
    }

    fn arm_bongo_pace(&mut self) {
        let Some(handle) = &self.loop_handle else {
            return;
        };
        if let Some(token) = self.bongo_pace.take() {
            handle.remove(token);
        }
        let pace = handle.insert_source(
            Timer::from_duration(Duration::from_millis(crate::gif::BONGO_PACE_MS)),
            |_, (), state: &mut Shell| {
                state.bongo_pace = None;
                state.bongo_pace_tick();
                // One-shot: the tick re-arms while the bongo is wanted.
                TimeoutAction::Drop
            },
        );
        self.bongo_pace = pace.ok();
    }

    /// F17 T12: one pace tick — advance the frame, repaint the Dashboard
    /// tab, re-arm while still wanted. Pausing, hiding the tab or
    /// closing the drawer lands here with `bongo_wanted()` false and
    /// drops the timer (no idle wakes).
    fn bongo_pace_tick(&mut self) {
        if !self.bongo_wanted() {
            return;
        }
        if let Some(frames) = &self.bongo_frames {
            self.bongo_frame = (self.bongo_frame + 1) % frames.len().max(1);
        }
        // F17 T19 (S24): only the frames actually showing the bongo cat
        // repaint, and only the strip that draws it — the visualizer
        // tick's rule. dirty_all swept every bar and every other output
        // at 10 fps for a 200×126 pixmap on one dashboard page.
        for frame in &mut self.desktop_frames {
            if frame.drawers().is_open(desktop::drawer::Drawer::Dashboard)
                && frame.dash_tab() == render::dashboard::DashTab::Dashboard
            {
                frame.mark_edge_dirty(desktop::frame::Edge::Top);
            }
        }
        self.draw();
        self.sync_bongo_pace();
    }

    /// F17 T9 S11: whether any output shows the dashboard drawer with the
    /// Media tab active — the crown's surface, and with a PLAYING player
    /// also the visualizer process's whole reason to exist.
    fn media_tab_visible(&self) -> bool {
        self.desktop_frames.iter().any(|frame| {
            frame.drawers().is_open(desktop::drawer::Drawer::Dashboard)
                && frame.dash_tab() == render::dashboard::DashTab::Media
        })
    }

    /// F17 T9 S11: the visualizer lifecycle — the process and the ~30 fps
    /// repaint pace exist exactly while a Media tab is visible AND its
    /// displayed player is playing; hide, pause or exit drops the handle
    /// (kill + reap + config delete). Absent or dying cava degrades to
    /// the static crown with ONE log line per session each; the shell
    /// never exits and never retries per frame. Runs on every desktop
    /// draw and every media event — the same sync points the artwork
    /// uses, both of which cover open/close, tab switches and status
    /// changes.
    fn sync_visualizer(&mut self) {
        let wanted = self.media_tab_visible()
            && media_panel::panel_player(&self.media.players)
                .is_some_and(|player| player.status == media::PlaybackStatus::Playing);
        if wanted {
            if self.visualizer.is_none() {
                match spectrum::Visualizer::start() {
                    Ok(visualizer) => self.visualizer = Some(visualizer),
                    Err(why) => {
                        if !self.visualizer_logged_absent {
                            self.visualizer_logged_absent = true;
                            eprintln!(
                                "oh-shell: {why} — the media spectrum draws static bars (optional dependency)"
                            );
                        }
                    }
                }
            }
            // A death is logged once per session for the run that died;
            // a respawn is a fresh run with its own single death line.
            self.arm_visualizer_pace();
        } else if self.visualizer.is_some() || self.visualizer_pace.is_some() {
            self.visualizer = None; // Drop: kill + reap + config delete
            if let Some(token) = self.visualizer_pace.take() {
                if let Some(handle) = &self.loop_handle {
                    handle.remove(token);
                }
            }
        }
    }

    /// F17 T9 S11: the bounded one-shot pace — 33ms ticks while the
    /// visualizer runs (≤30 fps, cava itself is pinned to the same rate
    /// by its generated config), dropped at the first idle tick (the
    /// drawer pace's rule: no idle wakes, no timer while hidden).
    fn arm_visualizer_pace(&mut self) {
        let Some(handle) = &self.loop_handle else {
            return;
        };
        if self.visualizer.is_none() {
            return; // static crown: nothing can change, stay dropped
        }
        if let Some(token) = self.visualizer_pace.take() {
            handle.remove(token);
        }
        let pace = handle.insert_source(
            Timer::from_duration(Duration::from_millis(33)),
            |_, (), state: &mut Shell| {
                state.visualizer_pace = None;
                state.visualizer_pace_tick();
                // One-shot: the tick re-arms while the visualizer runs.
                TimeoutAction::Drop
            },
        );
        self.visualizer_pace = pace.ok();
    }

    /// F17 T9 S11: one pace tick — repaint only when cava produced a
    /// NEW frame (a generation the last paint did not see), and only the
    /// Media tab's own strip (the top edge of the frames showing it). A
    /// dead cava logs once and falls back to static bars; the pace
    /// re-arms only while the visualizer still runs.
    fn visualizer_pace_tick(&mut self) {
        let Some(visualizer) = &self.visualizer else {
            return;
        };
        if let Some(death) = visualizer.death() {
            if !self.visualizer_logged_death {
                self.visualizer_logged_death = true;
                eprintln!(
                    "oh-shell: {death} — the media spectrum draws static bars"
                );
            }
            self.visualizer = None;
            self.dirty_all();
            self.draw();
            return; // static crown: no further pacing
        }
        let generation = visualizer.snapshot().map(|(generation, _)| generation);
        if generation != Some(self.painted_spectrum) {
            self.painted_spectrum = generation.unwrap_or(self.painted_spectrum);
            for frame in &mut self.desktop_frames {
                if frame.drawers().is_open(desktop::drawer::Drawer::Dashboard)
                    && frame.dash_tab() == render::dashboard::DashTab::Media
                {
                    frame.mark_edge_dirty(desktop::frame::Edge::Top);
                }
            }
            self.draw();
        }
        self.arm_visualizer_pace();
    }

    /// Whether any output shows the dashboard drawer.
    fn dashboard_open(&self) -> bool {
        self.desktop_frames
            .iter()
            .any(|frame| frame.drawers().is_open(desktop::drawer::Drawer::Dashboard))
    }

    /// F16 S15: the 500ms dashboard tick (riding the OSD timer, so no extra
    /// wakeup source). While a dashboard is open and a displayed player is
    /// playing, the estimated position advances and the page repaints;
    /// closed, this is a no-op. A real Position/Seeked event overwrites the
    /// estimate.
    fn dash_seek_tick(&mut self) {
        let open = self
            .desktop_frames
            .iter()
            .any(|frame| frame.drawers().is_open(desktop::drawer::Drawer::Dashboard));
        if !open {
            return;
        }
        // F17 T12: the user card's uptime line refreshes on the tick
        // (minute granularity, one /proc read per half second while the
        // drawer is open — the clock's own cadence).
        if self.dashboard_tab_visible() {
            self.user_info.uptime = crate::sysinfo::read_uptime()
                .map_or_else(String::new, crate::sysinfo::format_uptime);
        }
        // F17 T6 S8: a visible Performance tab repaints on the tick — the
        // sampler's thread lands a fresh snapshot every second and the
        // dials converge to it; hidden, the sampler is gone and this
        // never runs. F17 T12: the Dashboard tab rides the same tick for
        // the resource bars, uptime and clock.
        if self.stats_tab_visible() {
            self.dirty_all();
            self.draw();
            return;
        }
        if media::advance_positions(&mut self.media.players, 500_000) {
            self.dirty_all();
            self.draw();
        }
    }

    /// F16 T3: the popout's wheel — the reference sliders' own wheel
    /// steps through the existing write paths: one `SetVolume` per step
    /// from the sink's current value. The wheel carries no coordinates,
    /// so it aims with the last desktop pointer position.
    fn desktop_popout_axis(&mut self, surface: &wl_surface::WlSurface, vertical: AxisScroll) {
        // A wheel step never interleaves with a drag in flight.
        if self.popout_drag.is_some() {
            return;
        }
        let Some(up) = wheel_direction(vertical) else {
            return;
        };
        let aimed = self
            .desktop_pointer
            .as_ref()
            .filter(|(pointed, _)| pointed.id() == surface.id())
            .map(|(_, position)| *position);
        let Some((x, y)) = aimed else {
            return;
        };
        let Some(index) = self
            .desktop_frames
            .iter()
            .position(|frame| frame.owns_surface(surface))
        else {
            return;
        };
        if !matches!(
            self.desktop_frames[index].popout_slot_at(surface, x, y),
            Some(desktop::window::PopoutSlot::Volume(_))
        ) {
            return;
        }
        if let Some(command) = osd_wheel_volume(
            self.audio_state.output.volume,
            self.audio_state.output.available,
            up,
        ) {
            if let Some(commands) = &self.audio_commands {
                let _ = commands.send(command);
            }
            self.dirty_all();
            self.draw_desktop();
        }
    }

    fn desktop_osd_hit(
        &self,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) -> Option<(usize, render::controls::SliderKind, f64)> {
        let (index, frame) = self
            .desktop_frames
            .iter()
            .enumerate()
            .find(|(_, frame)| frame.owns_surface(surface))?;
        let (kind, fraction) = frame.osd_slot_at(surface, position.0, position.1)?;
        Some((index, kind, fraction))
    }

    /// F16 S7: begins the panel drag the press decided — through the
    /// SAME machines the horizontal paths drive (the shell's shared
    /// [`AudioDrag`]; the brightness latch + the gamma rig), never a
    /// second write path. A dimmed (unavailable) column consumes the
    /// press silently: no drag, no retry (the F10 panel's rule).
    fn desktop_osd_press(&mut self, index: usize, kind: render::controls::SliderKind, fraction: f64) {
        // A press inside the panel is hover evidence: it cancels the armed
        // hideDelay so the panel cannot close mid-drag (the routing is
        // frozen during the drag and would never refresh it).
        let drawer_now = self.desktop_now();
        if let Some(frame) = self.desktop_frames.get_mut(index) {
            frame
                .drawers_mut()
                .set_hover(desktop::drawer::Drawer::Osd, true, drawer_now);
        }
        let output_name = self
            .desktop_frames
            .get(index)
            .and_then(|frame| frame.output_name().map(str::to_string));
        let output_available = self
            .model_for_output(output_name.as_deref())
            .audio
            .output
            .available;
        match osd_press_decision(Some((kind, fraction)), output_available) {
            OsdPress::Volume(fraction) => {
                let now = Instant::now();
                let (step, command) = volume_slider_press(
                    &mut self.audio_drag,
                    &mut self.slider_gesture,
                    fraction,
                    now,
                );
                self.slider_edge = Some((index, desktop::frame::Edge::Right));
                self.send_drag_write(command);
                self.osd_drag = Some(OsdDrag { frame: index, kind });
                self.slider_repaint(step);
            }
            OsdPress::Brightness(fraction) => {
                let now = Instant::now();
                let step = self.slider_gesture.begin(fraction, now);
                self.slider_edge = Some((index, desktop::frame::Edge::Right));
                // F13 T1 S4: a new gesture — the rig may re-acquire.
                self.gamma_begin();
                self.slider_drag = true;
                self.store_brightness(render::controls::brightness_press(step.value));
                self.osd_drag = Some(OsdDrag { frame: index, kind });
                self.slider_repaint(step);
            }
            OsdPress::Inert => {}
        }
    }

    /// F16 S7: steers an in-flight panel drag from pointer motion on a
    /// desktop strip. Returns whether a drag consumed the event — the
    /// caller then freezes drawer routing, so the panel stays open while
    /// the pointer strays outside it. Motion off the right strip or a
    /// vanished page finishes the drag instead (the implicit grab keeps
    /// the events arriving on the pressed surface, so this only happens
    /// when the panel really closed).
    fn desktop_osd_drag_motion(&mut self, surface: &wl_surface::WlSurface, position: (f64, f64)) -> bool {
        let Some(drag) = self.osd_drag else {
            return false;
        };
        let Some(frame) = self.desktop_frames.get(drag.frame) else {
            self.desktop_osd_drag_release();
            return false;
        };
        let Some(fraction) = frame.osd_steering_fraction(surface, drag.kind, position.0, position.1)
        else {
            self.desktop_osd_drag_release();
            return true;
        };
        let now = Instant::now();
        let step = match drag.kind {
            render::controls::SliderKind::Volume => {
                // T2 S3's machine: live preview + paced tagged writes;
                // the release/leave commit guarantees the final value.
                let (step, command) = volume_slider_motion(
                    &mut self.audio_drag,
                    &mut self.slider_gesture,
                    fraction,
                    now,
                );
                if let Some(command) = command {
                    self.send_drag_write(command);
                }
                step
            }
            render::controls::SliderKind::Brightness => {
                // F13's single write path, driven live like the bar's
                // brightness slider: the fill follows immediately.
                let step = self.slider_gesture.motion(fraction, now);
                self.store_brightness(render::controls::brightness_press(step.value));
                step
            }
            _ => return true,
        };
        // One repaint per frame, never one per motion event.
        self.slider_repaint(step);
        true
    }

    /// F16 S7: the panel drag's release — wherever the pointer is (a
    /// release outside the panel commits the same as one inside it). The
    /// F13 settle rules own the commit: the volume's tagged final write
    /// lands exactly once, the brightness value is already live and
    /// commits immediately. Consuming a finished latch is a no-op.
    fn desktop_osd_drag_release(&mut self) {
        let Some(drag) = self.osd_drag.take() else {
            return;
        };
        match drag.kind {
            render::controls::SliderKind::Volume => {
                let command = volume_slider_release(
                    &mut self.audio_drag,
                    &mut self.slider_gesture,
                    &self.audio_state.output,
                );
                if let Some(command) = command {
                    self.send_drag_write(command);
                }
            }
            render::controls::SliderKind::Brightness => {
                self.finish_brightness_drag();
                self.slider_gesture.release();
            }
            _ => {}
        }
        // The final value was guaranteed above; paint it once and stop the
        // paced timer. Consuming a finished gesture is a no-op.
        self.slider_finish_paint();
    }

    /// F16 S7: the panel's wheel — the reference sliders' own wheel
    /// steps through the existing write paths: one `SetVolume` per step
    /// from the sink's current value, one brightness percent per step
    /// through `store_brightness`. The wheel carries no coordinates, so
    /// it aims with the last desktop pointer position; a column that is
    /// not under the pointer steps nothing.
    fn desktop_osd_axis(&mut self, surface: &wl_surface::WlSurface, vertical: AxisScroll) {
        // A wheel step never interleaves with a drag in flight: the drag
        // owns the value until its release commit.
        if self.osd_drag.is_some() {
            return;
        }
        let Some(up) = wheel_direction(vertical) else {
            return;
        };
        let aimed = self
            .desktop_pointer
            .as_ref()
            .filter(|(pointed, _)| pointed.id() == surface.id())
            .map(|(_, position)| *position);
        let Some((x, y)) = aimed else {
            return;
        };
        let Some(index) = self
            .desktop_frames
            .iter()
            .position(|frame| frame.owns_surface(surface))
        else {
            return;
        };
        let Some((kind, _)) = self.desktop_frames[index].osd_slot_at(surface, x, y) else {
            return;
        };
        match kind {
            render::controls::SliderKind::Volume => {
                let Some(command) = osd_wheel_volume(
                    self.audio_state.output.volume,
                    self.audio_state.output.available,
                    up,
                ) else {
                    return;
                };
                if let Some(commands) = &self.audio_commands {
                    let _ = commands.send(command);
                }
                // The rail's mute press repaints now and trusts the echo.
                self.dirty_all();
                self.draw();
            }
            render::controls::SliderKind::Brightness => {
                if self.store_brightness(osd_wheel_brightness(self.brightness, up)) {
                    self.dirty_all();
                    self.draw();
                }
            }
            _ => {}
        }
    }

    /// F16 S7: framed-desktop mode shows device changes through the OSD
    /// panel — the reference Wrapper's `show()`: it opens on change and
    /// hides after its hideDelay unless a pointer hovers it. The
    /// floating pill never appears in framed mode (item 5: show only the
    /// panel); the horizontal bar keeps it, untouched.
    fn osd_announce_panel(&mut self) {
        let now = self.desktop_now();
        let mut changed = false;
        for frame in &mut self.desktop_frames {
            changed |= frame.drawers_mut().announce(
                desktop::drawer::Drawer::Osd,
                desktop::drawer::OSD_HIDE_DELAY_MS,
                now,
            );
            // F16 T3: the announcement is a close_all — the popout's
            // routing memory goes with it.
            frame.reset_popout_routing();
        }
        if changed {
            self.apply_desktop_drawers();
        } else {
            // Only the hideDelay moved: no pixels changed, so no repaint
            // (the pace timer just follows the new deadline).
            self.arm_drawer_pace();
        }
    }

    /// F15 T5: pointer enter/motion on a desktop strip. The surface
    /// maps to its frame and the output-space point to a drawer hit
    /// (shown contents first, then the hot-edge band); the frame's
    /// routed memory decides the transitions — an identical re-hit
    /// decides nothing, so repeated motion never resets a grace — and
    /// the state re-plans the strips.
    fn desktop_drawer_motion(&mut self, surface: &wl_surface::WlSurface, position: (f64, f64)) {
        let index = self
            .desktop_frames
            .iter()
            .position(|frame| frame.owns_surface(surface));
        let Some(index) = index else {
            return;
        };
        let hit = self.desktop_frames[index]
            .surface_point(surface, position.0, position.1)
            .and_then(|(_, point)| {
                self.desktop_frames[index].drawer_hit_at(&self.bar_config.document.desktop, point)
            });
        let events = self.desktop_frames[index].route_drawer_hit(hit);
        self.apply_desktop_drawer_events(index, events);
        self.desktop_popout_motion(index, surface, position);
    }

    /// F16 T3 (S1): the popout half of the same motion — only the left
    /// strip carries rail items and the box (the other strips are no
    /// evidence, exactly like the drawers' routing memory). The hit is
    /// the box's containment first, then the rail item's popout focus
    /// ([`rail_popout_focus`]) or a blank rail; the routed memory decides
    /// the transitions and the state re-plans.
    fn desktop_popout_motion(
        &mut self,
        index: usize,
        surface: &wl_surface::WlSurface,
        position: (f64, f64),
    ) {
        if self.desktop_frames[index].surface_edge(surface) != Some(desktop::frame::Edge::Left) {
            return;
        }
        let Some(point) = self.desktop_frames[index]
            .surface_point(surface, position.0, position.1)
            .map(|(_, point)| point)
        else {
            return;
        };
        let desktop = self.bar_config.document.desktop.clone();
        // The immutable decision half: containment, rail item, focus.
        enum RailDecision {
            Box,
            Item(desktop::popout::Popout, f32),
            Blank,
        }
        // The per-output model first (the resolver's cache borrows the
        // shell mutably); the frame borrow below stays immutable.
        let output_name = self.desktop_frames[index].output_name().map(str::to_string);
        let model = self.model_for_output(output_name.as_deref());
        let tray_menu_on = tray_menu_enabled(&self.bar_config.document);
        let decision = {
            let frame = &self.desktop_frames[index];
            if frame.popout_contains(&desktop, point) {
                RailDecision::Box
            } else {
                let item = frame.rail_layout().and_then(|rail| rail.hit_at(point.0, point.1));
                match item {
                    Some(item) => {
                        // S14: an identity this frame saw answer EMPTY routes
                        // the tip, never another doomed fetch (the live
                        // Cachy-Update applet's permanently empty menu).
                        let known_empty =
                            frame.drawers().popout().tray_menu_known_empty_state();
                        let tray_has_menu = match &item.target {
                            render::rail::RailTarget::Tray { key } => {
                                let menu = self.tray_items.iter().find(|tray| &tray.key == key).and_then(
                                    |tray| {
                                        tray.menu
                                            .as_deref()
                                            .map(|path| (tray.service.as_str(), path))
                                    },
                                );
                                tray_hover_has_menu(menu, known_empty)
                            }
                            _ => false,
                        };
                        match rail_popout_focus(
                            &item.target,
                            &model.focused_app,
                            tray_has_menu,
                            tray_menu_on,
                        ) {
                            Some(popout) => {
                                RailDecision::Item(popout, item.rect.1 + item.rect.3 / 2.0)
                            }
                            None => RailDecision::Blank,
                        }
                    }
                    None => RailDecision::Blank,
                }
            }
        };
        let (hit, center) = match decision {
            RailDecision::Box => (Some(desktop::popout::PopoutPointerHit::Box), None),
            RailDecision::Item(popout, center) => {
                trace::hover_line(|| {
                    format!("[hover] rail hit -> {popout:?} center={center:.0}")
                });
                (Some(desktop::popout::PopoutPointerHit::Rail(popout)), Some(center))
            }
            RailDecision::Blank => (Some(desktop::popout::PopoutPointerHit::RailBlank), None),
        };
        let events = self.desktop_frames[index].route_popout_hit(hit);
        trace::hover_line(|| format!("[hover] routed {events:?}"));
        self.apply_popout_events(index, events, center);
    }

    /// F16 T3: applies the routed popout events at the routing instant,
    /// requests a tray menu for a freshly focused tray popout, then
    /// bridges and redraws. An empty decision draws nothing.
    fn apply_popout_events(
        &mut self,
        index: usize,
        events: Vec<desktop::popout::PopoutPointerEvent>,
        center: Option<f32>,
    ) {
        if events.is_empty() {
            return;
        }
        // The tray-menu request first (immutable pass): the worker fetch
        // happens after the mutable frame block below. A TrayTip resolves
        // its title here too (the item's SNI Title, falling back to its
        // Id — the honest names the item itself advertises).
        let mut menu_request: Option<(String, String, String)> = None;
        let mut tip_request: Option<(String, String)> = None;
        for event in &events {
            if let desktop::popout::PopoutPointerEvent::Open(
                desktop::popout::Popout::TrayMenu { key },
            ) = event
            {
                menu_request = self.tray_items.iter().find(|item| &item.key == key).and_then(
                    |item| {
                        item.menu
                            .clone()
                            .map(|path| (item.service.clone(), path, key.clone()))
                    },
                );
            }
            if let desktop::popout::PopoutPointerEvent::Open(
                desktop::popout::Popout::TrayTip { key },
            ) = event
            {
                tip_request = self.tray_items.iter().find(|tray| &tray.key == key).and_then(
                    |tray| {
                        let title =
                            if tray.title.is_empty() { &tray.id } else { &tray.title };
                        Some((key.clone(), title.clone()))
                    },
                );
            }
        }
        let now = self.desktop_now();
        {
            let Some(frame) = self.desktop_frames.get_mut(index) else {
                return;
            };
            // S6: the tip's title lands before the events drive the
            // focus, so the page renders from the first draw.
            if let Some((tip_key, tip_title)) = &tip_request {
                frame.set_tray_tip(tip_key, tip_title);
            }
            for event in events {
                match event {
                    desktop::popout::PopoutPointerEvent::Open(popout) => {
                        let center =
                            center.unwrap_or_else(|| frame.drawers().popout().center());
                        // A modal drawer refuses: forget the routing hit,
                        // so the pointer re-decides once the modal closes
                        // instead of trusting a hit the state refused.
                        if !frame.drawers_mut().focus_popout(popout.clone(), center, now) {
                            frame.reset_popout_routing();
                        } else if frame.drawers().popout().current() == Some(&popout)
                            && frame.drawers().popout().fade() < 1.0
                        {
                            // An identity switch owes pixels AT ONCE: the
                            // outgoing page cross-fades, and the arriving
                            // page's extent re-measures only in a draw
                            // (`set_popout_extent` rides the frame sweep).
                            // A switch whose first instants move no SPAN —
                            // the center still eases from the old item, the
                            // height not yet retargeted, the fade invisible
                            // to the spans — could leave the frame un-dirty,
                            // so no draw ran, the arriving page kept the
                            // previous panel's box height («paso de la
                            // lista de wifi y paso al de audio, aun se
                            // mantiene el tamaño del hover»). One mark per
                            // switch, every popout pair, both directions —
                            // never per frame, never while idle (the
                            // b451778 event gates' own shape; no S27
                            // resize churn, no idle animation).
                            frame.mark_edge_dirty(desktop::frame::Edge::Left);
                        }
                    }
                    desktop::popout::PopoutPointerEvent::Keep => {
                        let center =
                            center.unwrap_or_else(|| frame.drawers().popout().center());
                        frame.drawers_mut().keep_popout(center, now);
                    }
                    desktop::popout::PopoutPointerEvent::Hover(hovering) => {
                        frame.drawers_mut().popout_hover(hovering, now);
                    }
                    desktop::popout::PopoutPointerEvent::Blank => {
                        frame.drawers_mut().blank_popout_rail(now);
                    }
                }
            }
        }
        // The worker fetch (the target routes the layout event into the
        // frame's popout instead of the floating popup).
        if let Some((service, path, key)) = menu_request {
            let wanted = self.desktop_frames.get(index).is_some_and(|frame| {
                frame.drawers().popout().current()
                    == Some(&desktop::popout::Popout::TrayMenu { key: key.clone() })
                    && !frame.has_tray_menu(&key, &service, &path)
            });
            trace::hover_line(|| {
                format!("[hover] menu fetch key={key} service={service} path={path} wanted={wanted}")
            });
            if wanted {
                // No empty box while the layout loads: the box stays
                // suppressed until the answer is adopted.
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame.drawers_mut().set_popout_ready(false, now);
                }
                self.popout_menu_target =
                    Some((index, key, service.clone(), path.clone()));
                self.menu_worker.open(service, path);
            }
        }
        self.apply_desktop_drawers();
    }

    /// F16 T3: keeps the tray-menu popout's worker/fetch state in sync
    /// with the live popouts — the single choke point every drawer drive
    /// runs through. When no frame holds the targeted tray-menu popout
    /// any more (closed, switched away, suppressed by a modal drawer),
    /// the worker's watch stops and the stored tree clears. Returns
    /// whether state was cleaned (the caller's draw covers the repaint).
    fn sync_popout_menu_state(&mut self) -> bool {
        let live = self.desktop_frames.iter().enumerate().find_map(|(index, frame)| {
            let state = frame.drawers().popout();
            if !state.wants_content() {
                return None;
            }
            state.current().and_then(|popout| match popout {
                desktop::popout::Popout::TrayMenu { key } => Some((index, key.clone())),
                _ => None,
            })
        });
        match (self.popout_menu_target.take(), live) {
            (Some((old_index, old_key, service, path)), Some((index, key)))
                if old_index == index && old_key == key =>
            {
                // Still live: keep the target.
                self.popout_menu_target = Some((old_index, old_key, service, path));
                false
            }
            (Some((old_index, ..)), _) => {
                self.menu_worker.close();
                if let Some(frame) = self.desktop_frames.get_mut(old_index) {
                    frame.clear_tray_menu();
                }
                true
            }
            (None, _) => false,
        }
    }

    /// F15 T5: the pointer left a desktop strip. Only the frame's routed
    /// memory decides (a leave carries no coordinates): the grace arms
    /// once and a redundant Leave — one that followed the pointer out of
    /// every zone already — never resets it.
    fn desktop_drawer_leave(&mut self, surface: &wl_surface::WlSurface) {
        let index = self
            .desktop_frames
            .iter()
            .position(|frame| frame.owns_surface(surface));
        let Some(index) = index else {
            return;
        };
        let events = self.desktop_frames[index].route_drawer_leave();
        self.apply_desktop_drawer_events(index, events);
        // F16 T3: the popout's own leave — only the left strip's matters
        // (the rail and the box live there); another strip's leave is no
        // evidence and never resets an armed grace.
        if self.desktop_frames[index].surface_edge(surface) == Some(desktop::frame::Edge::Left) {
            let events = self.desktop_frames[index].route_popout_leave();
            self.apply_popout_events(index, events, None);
        }
    }

    /// F15 T5: applies the routed drawer events at the routing instant,
    /// then bridges and redraws. An empty decision draws nothing.
    fn apply_desktop_drawer_events(
        &mut self,
        index: usize,
        events: Vec<desktop::window::DrawerPointerEvent>,
    ) {
        if events.is_empty() {
            return;
        }
        let now = self.desktop_now();
        let mut opened_launcher = false;
        {
            let Some(frame) = self.desktop_frames.get_mut(index) else {
                return;
            };
            for event in events {
                match event {
                    desktop::window::DrawerPointerEvent::EdgeEnter(drawer) => {
                        frame.drawers_mut().edge_enter(drawer, now);
                        if drawer == desktop::drawer::Drawer::Launcher
                            && frame.drawers().is_open(drawer)
                        {
                            opened_launcher = true;
                        }
                    }
                    desktop::window::DrawerPointerEvent::KeepPeek(drawer) => {
                        frame.drawers_mut().keep_peek(drawer);
                    }
                    desktop::window::DrawerPointerEvent::EdgeLeave(drawer) => {
                        frame.drawers_mut().edge_leave(drawer, now);
                    }
                    desktop::window::DrawerPointerEvent::Hover(drawer, hovering) => {
                        frame.drawers_mut().set_hover(drawer, hovering, now);
                    }
                }
            }
        }
        if opened_launcher {
            // F16 T4 (S5): the hot edge that opened this launcher makes
            // its output the one owner.
            self.launcher_owner = Some(index);
        }
        self.apply_desktop_drawers();
    }

    /// F15 T5: the model-event drawer drive — repaints the dirty strips
    /// with the fresh model (the draw re-measures the drawers' boxes),
    /// then bridges the drawer state into the geometry and re-arms the
    /// pace timer. Idle-safe by construction: a strip set that did not
    /// re-plan draws nothing, an identical plan re-plans nothing, and
    /// the timer arms only while some frame owes a wakeup.
    fn drive_desktop_drawers(&mut self) {
        self.draw_desktop();
        self.apply_desktop_drawers();
    }

    /// Arbitrates the one launcher owner from live state, closing every
    /// other open launcher. Returns the owner.
    fn arbitrate_desktop_launchers(&mut self) -> Option<usize> {
        let open: Vec<usize> = (0..self.desktop_frames.len())
            .filter(|index| {
                self.desktop_frames[*index]
                    .drawers()
                    .is_open(desktop::drawer::Drawer::Launcher)
            })
            .collect();
        let holder = arbitrate_launcher_owner(self.launcher_owner, &open);
        self.launcher_owner = holder;
        if let Some(owner) = holder {
            let now = self.desktop_now();
            for index in 0..self.desktop_frames.len() {
                if index != owner
                    && self.desktop_frames[index]
                        .drawers()
                        .is_open(desktop::drawer::Drawer::Launcher)
                {
                    self.desktop_frames[index]
                        .drawers_mut()
                        .close_direct(desktop::drawer::Drawer::Launcher, now);
                }
            }
        }
        holder
    }

    /// Keeps the shell's ONE launcher surface matching the owner's drawer:
    /// created when it opens, DESTROYED (not null-buffered) when it closes,
    /// and recreated when the owner moves to another output. The surface
    /// itself owns the keyboard, the pointer and the outside-click area, so
    /// no grab mirror or catcher state can outlive it.
    fn sync_launcher_surface(&mut self) {
        let (open, engaged, output) = match self
            .launcher_owner
            .and_then(|index| self.desktop_frames.get(index))
        {
            Some(frame) => (
                frame.drawers().is_open(desktop::drawer::Drawer::Launcher),
                frame.launcher_engaged(),
                frame.output().cloned(),
            ),
            None => (false, false, None),
        };
        let desire = desktop::launcher_surface::launcher_desire(open, engaged);
        let current = self.launcher_surface.as_ref().map(|surface| {
            desktop::launcher_surface::SurfaceState {
                scope: surface.scope(),
                owner_matches: surface.output_matches(output.as_ref()),
            }
        });
        match desktop::launcher_surface::surface_action(desire, current) {
            desktop::launcher_surface::SurfaceAction::Keep
            | desktop::launcher_surface::SurfaceAction::InputChanged => {}
            desktop::launcher_surface::SurfaceAction::Create => {
                self.create_launcher_surface(output);
            }
            desktop::launcher_surface::SurfaceAction::Destroy => {
                self.destroy_launcher_surface();
            }
            desktop::launcher_surface::SurfaceAction::Recreate => {
                self.destroy_launcher_surface();
                self.create_launcher_surface(output);
            }
        }
    }

    /// Creates the launcher overlay on `output` (the correct initial
    /// commit → configure → attach handshake lives in the surface).
    fn create_launcher_surface(&mut self, output: Option<wl_output::WlOutput>) {
        let (Some(compositor), Some(layer_shell)) =
            (self.compositor.as_ref(), self.layer_shell.as_ref())
        else {
            return;
        };
        self.launcher_surface = Some(desktop::launcher_surface::LauncherSurface::new(
            compositor,
            layer_shell,
            &self.qh,
            output,
        ));
    }

    /// Destroys the launcher overlay: dropping the layer surface sends the
    /// protocol destroy, so the surface, its keyboard and its input region
    /// are gone together. The published page retires with it.
    fn destroy_launcher_surface(&mut self) {
        if self.launcher_surface.take().is_none() {
            return;
        }
        self.launcher_focus = None;
        self.stop_launcher_repeat();
        // No surface, no routable page anywhere: every frame's published
        // layout retires together (the owner may already have moved).
        for frame in &mut self.desktop_frames {
            frame.retire_launcher_page();
        }
        // F17 memory task: the closing launcher freed its shm pools and the
        // carousel's decoded thumbnails (`launcher_reset` clears the cache
        // on the same close). glibc otherwise keeps those heap pages
        // resident — the same rule the settings panel applies above — so
        // hand them back and the shell's RSS follows what the drawer
        // actually holds. Cheap when there is nothing to release (the
        // other close paths that tear the launcher down for hotplug or
        // shutdown just run a no-op trim).
        unsafe {
            libc::malloc_trim(0);
        }
    }

    /// Re-applies the launcher surface's input region: the whole output once
    /// the launcher is engaged (an outside click closes and is consumed),
    /// only the page plus the hot-edge path while it is an untouched peek,
    /// and NOTHING while no page is visible in the current buffer (the
    /// surface's own rule: no input without a painted page). The page box is
    /// laid out from the surface's configured size, never the frame's
    /// possibly stale output size.
    fn sync_launcher_input(&mut self) {
        let Some(owner) = self.launcher_owner else {
            return;
        };
        let Some(frame) = self.desktop_frames.get(owner) else {
            return;
        };
        let engaged = frame.launcher_engaged();
        let scope = if engaged {
            desktop::launcher_surface::LauncherInputScope::Engaged
        } else {
            desktop::launcher_surface::LauncherInputScope::Peek
        };
        let desktop = &self.bar_config.document.desktop;
        // Speak the scope BEFORE computing its region: the region must be
        // the CURRENT scope, never the previous one (a peek that just
        // engaged widens in this same drive).
        let screen = match self.launcher_surface.as_mut() {
            Some(surface) => {
                surface.set_scope(scope);
                surface.size()
            }
            None => return,
        };
        // The surface's own page rule decides: no visible page, no input.
        let rects = match self.launcher_surface.as_ref() {
            Some(surface) => surface.input(
                frame.launcher_page_box(desktop, screen),
                frame.launcher_hot_edge_rect(desktop, screen),
            ),
            None => return,
        };
        let Some(surface) = self.launcher_surface.as_mut() else {
            return;
        };
        if let Some(compositor) = self.compositor.as_ref() {
            surface.set_input(compositor, rects);
        }
    }

    /// Paints and commits the launcher surface when it owes a frame. The
    /// ONE request is the owning frame's launcher dirty flag (never a
    /// surface-local flag), and the page is painted at the surface's own
    /// configured size. A paint that could not produce a page releases the
    /// input region and the keyboard instead of keeping an invisible
    /// Exclusive overlay.
    fn draw_launcher_surface(&mut self) {
        let Some(owner) = self.launcher_owner else {
            return;
        };
        let Some(frame) = self.desktop_frames.get(owner) else {
            return;
        };
        let dirty = frame.launcher_wants_draw();
        let Some(surface) = self.launcher_surface.as_mut() else {
            return;
        };
        if !surface.wants_draw(dirty) {
            return;
        }
        let screen = surface.size();
        let shm = &self.shm;
        let config = &self.bar_config;
        let scale = self.scale;
        let engine = &mut self.engine;
        let Some(frame) = self.desktop_frames.get_mut(owner) else {
            return;
        };
        let painted = surface.draw(shm, scale, |pixmap| {
            frame.paint_launcher_surface(pixmap, engine, config, scale, screen)
        });
        if !painted {
            if let Some(compositor) = self.compositor.as_ref() {
                surface.release_control(compositor);
            }
        }
        // The committed page is the only input authority: apply or release.
        self.sync_launcher_input();
    }

    /// Removes one desktop frame and rebases every index that referenced it
    /// (the launcher owner, the wallpaper worker's per-frame origins). Its
    /// strips and the launcher surface it owned are destroyed first: a
    /// dropped proxy must never leave a stuck input surface behind.
    fn remove_desktop_frame(&mut self, pos: usize) {
        if pos >= self.desktop_frames.len() {
            return;
        }
        // The desktop-hosted settings panel follows its frame (L8 S3
        // #10): the removed frame takes the panel with it through the
        // REAL teardown, later frames shift the host index down.
        match settings_host_after_frame_removal(self.settings_frame_index, pos) {
            None => {
                if self.settings.desktop_layout.is_some() {
                    self.close_desktop_settings();
                }
            }
            Some(host) => self.settings_frame_index = Some(host),
        }
        // A queued scan outlives the frame that asked for it: keep the
        // request and hand it to a surviving carousel after the removal.
        let pending_scan = self
            .desktop_frames
            .get(pos)
            .and_then(|frame| frame.launcher_pending_scan());
        // The launcher surface belongs to the owner's output: dropping the
        // output destroys it (never a null-buffered leftover).
        if self.launcher_owner == Some(pos) {
            self.destroy_launcher_surface();
        }
        // Queued previews carry frame indices: the removed frame's drop and
        // every later frame's origin shifts down with it (rebased, not
        // cancelled and re-requested, so no request mark goes stale).
        self.wallpaper_worker.rebase_previews(pos);
        if let Some(frame) = self.desktop_frames.get_mut(pos) {
            frame.hide();
        }
        self.desktop_frames.remove(pos);
        // The frame's panels died with it: the drawer-drive reconcile
        // never sees a frame that is already gone — stop the
        // discovery here (the classic-bar switch's rule).
        self.reconcile_bluetooth_scan();
        self.launcher_owner = rebase_launcher_owner(self.launcher_owner, pos);
        if let Some(dir) = pending_scan {
            for frame in &mut self.desktop_frames {
                frame.launcher_adopt_pending_scan(&dir);
            }
        }
        if !self.desktop_frames.is_empty() {
            self.sync_wallpaper_needs();
        }
    }

    /// F17 T12: the user card's static rows. The distro name comes from
    /// `/etc/os-release`, the compositor from the same environment rule
    /// the IPC backend uses; the uptime starts from one immediate read
    /// and refreshes on the dashboard tick.
    fn seed_user_info(&mut self) {
        let distro = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|contents| crate::sysinfo::distro_name(&contents))
            .unwrap_or_default();
        let compositor = crate::sysinfo::compositor_name(
            std::env::var("SWAYSOCK").ok().as_deref(),
            std::env::var("NIRI_SOCKET").ok().as_deref(),
        );
        let uptime = crate::sysinfo::read_uptime()
            .map_or_else(String::new, crate::sysinfo::format_uptime);
        self.user_info = render::UserInfo { distro, compositor, uptime };
    }

    /// F15 T5: bridges every frame's drawer state into its geometry and
    /// redraws the strips that re-planned, then arms the pace timer
    /// while any frame still owes a wakeup. An idle bridge re-plans
    /// nothing and the timer stays dropped — no idle wakes.
    fn apply_desktop_drawers(&mut self) {
        // F18 T2 (S4): the grab invariant rides the one choke point —
        // an entry whose page stopped being visible (an OSD announce, a
        // drawer opening, another popout taking the box, the box
        // closing) releases the keyboard right here, before the strips
        // re-plan with the fresh state.
        self.reconcile_wifi_entry_grab();
        // F18 T3 (S5): the scan follows the panel's visibility through
        // the same choke point (open → StartDiscovery, closed → stop).
        self.reconcile_bluetooth_scan();
        // F17 T6 S8: the sampler follows the Performance tab's visibility
        // through the one choke point every drawer drive runs through.
        // F17 T12: the Dashboard tab's own lazy assets (weather, avatar,
        // bongo frames, pace) follow the drawer through the same point.
        self.sync_stats_sampler();
        self.sync_dashboard_state();
        // F17 T19 (S24): which frames were still mid-drive before this
        // one — a frame that settles in this drive (its last leg retired,
        // its grace expired) is the moment its transient allocations are
        // all free and one trim hands them back (the launcher close's
        // rule, generalized to every drawer).
        let settle_now = self.desktop_now();
        let settling_before: Vec<bool> = self
            .desktop_frames
            .iter()
            .map(|frame| drawer_frame_delay(settle_now, frame.drawers()).is_some())
            .collect();
        // F16 T3: the tray-menu popout's worker state follows its popout
        // (a close, a switch or a modal suppression stops the fetch); a
        // cleared tree marks its frame dirty for the draw below.
        self.sync_popout_menu_state();
        // F16 T4 (S5): the whole shell arbitrates ONE launcher owner. It is
        // applied before the strips re-plan so a losing launcher closes at
        // this drive.
        self.arbitrate_desktop_launchers();
        let layer_shell = self.layer_shell.as_ref();
        let mut closed_frames: Vec<usize> = Vec::new();
        for index in 0..self.desktop_frames.len() {
            self.desktop_frames[index]
                .apply_drawers(&self.bar_config, layer_shell, &self.shm, &self.qh);
            // The launcher surface follows the drawer's animated span, so
            // every driven instant repaints its page.
            if self.desktop_frames[index]
                .drawers()
                .is_open(desktop::drawer::Drawer::Launcher)
            {
                self.desktop_frames[index].mark_launcher_dirty();
            }
            // F16 T4: the one close choke point — every drawer drive
            // retires the typed state when the launcher's target is no
            // longer open (Escape, launch, another drawer, the leave
            // grace, a reload, the profile hiding).
            if self.desktop_frames[index].sync_launcher_closed() {
                self.desktop_frames[index].mark_dirty();
                closed_frames.push(index);
            }
        }
        // A close may have changed the owner: plan again from the settled
        // state before the surface and the draw follow it.
        self.arbitrate_desktop_launchers();
        if !closed_frames.is_empty() {
            // A closed launcher stops any synthesized repeat with its
            // surface (the compositor's leave/release also stops SCTK's
            // timer).
            if self.launcher_owner.is_none() {
                self.stop_launcher_repeat();
            }
            // F16 T5: only the closed frame's queued previews return (the
            // idle-memory rule); another monitor's scan/decodes and every
            // queued pick stay.
            for index in closed_frames {
                self.wallpaper_worker.cancel_previews(index);
            }
        }
        self.draw_desktop();
        // The draw re-measured the page: the surface's span, input region
        // and pixels follow the settled geometry.
        self.sync_launcher_surface();
        self.sync_launcher_input();
        self.draw_launcher_surface();
        // F17 T19 (S24): a drive that settled a closing drawer hands the
        // freed pages back. Measured guard: the glyph raster cache is NOT
        // cleared here — clearing it regressed the open→close→reopen
        // pattern (each reopen re-rasterized every page glyph while the
        // freed bitmaps fragmented the heap; plateau +1 MB). Trim alone is
        // a cheap no-op when nothing was released.
        let settle_after = self.desktop_now();
        if self.desktop_frames.iter().enumerate().any(|(index, frame)| {
            settling_before[index]
                && drawer_frame_delay(settle_after, frame.drawers()).is_none()
        }) {
            unsafe {
                libc::malloc_trim(0);
            }
        }
        self.arm_drawer_pace();
    }

    /// F15 T5: the soonest any frame must be driven again, as a delay
    /// from now. `None` = every frame settled and no grace armed.
    fn next_drawer_delay(&self) -> Option<Duration> {
        let now = self.desktop_now();
        self.desktop_frames
            .iter()
            .filter_map(|frame| drawer_frame_delay(now, frame.drawers()))
            .min()
    }

    /// F15 T5: one bounded-deadline timer while any frame animates or
    /// holds an armed grace (the gamma pace's rule). Re-arming replaces
    /// the registration so a nearer deadline is honored at once; the
    /// timer drops itself at the first idle tick.
    fn arm_drawer_pace(&mut self) {
        let Some(handle) = &self.loop_handle else {
            return;
        };
        if let Some(token) = self.drawer_pace.take() {
            handle.remove(token);
        }
        let Some(delay) = self.next_drawer_delay() else {
            return; // idle everywhere: stay dropped
        };
        let pace = handle.insert_source(
            Timer::from_duration(delay),
            |_, (), state: &mut Shell| {
                state.drawer_pace = None;
                state.drawer_pace_tick();
                // One-shot: the tick re-arms a fresh registration while
                // wakeups remain.
                TimeoutAction::Drop
            },
        );
        self.drawer_pace = pace.ok();
    }

    /// F15 T5: the pace tick — advances every due frame's legs, fires
    /// due graces, re-plans, redraws what moved, and re-arms while some
    /// frame still owes a wakeup.
    fn drawer_pace_tick(&mut self) {
        let now = self.desktop_now();
        for index in 0..self.desktop_frames.len() {
            if self.desktop_frames[index].drawers().next_wakeup().is_none() {
                continue; // settled frames never wake the timer
            }
            let drawers = self.desktop_frames[index].drawers_mut();
            drawers.tick(now);
            drawers.expire_due_leave(now);
        }
        self.apply_desktop_drawers();
    }

    /// F15 T5: the monotonic instant the drawer states' Durations run on.
    fn desktop_now(&self) -> Duration {
        self.drawer_clock.elapsed()
    }

    fn handle_move(&mut self, x: f32, y: f32) {
        self.pointer_pos = (x, y);
        if self.settings.open {
            if self.settings.drag.is_some() {
                self.settings_move(x);
            }
            // F14: the hovered swatch draws its ring; changes repaint the
            // panel's host surface (bar canvas or the desktop's sheet).
            let new_hover = self.settings_layout().and_then(|panel| panel.swatch_at(x, y));
            if new_hover != self.settings.hover_swatch {
                self.settings.hover_swatch = new_hover;
                self.redraw_settings_host();
            }
            return;
        }
        if self.audio_panel_open {
            // T2 S3: the drawn value follows the pointer live AND the real
            // volume follows it — the machine coalesces at the source (one
            // tagged in-flight write, one pending value), so a slow wpctl
            // can never queue the gesture; the final value is guaranteed by
            // the release/leave commit (`finish_audio_drag`).
            if self.audio_drag.dragging() {
                if let Some(panel) = self.active_layout().and_then(|l| l.audio_panel) {
                    let next = render::audio_slider_fraction(x, panel.groove);
                    if self.audio_drag.display() != Some(next) {
                        self.mark_active_dirty();
                    }
                    if let Some(command) = self.audio_drag.move_to(next, Instant::now()) {
                        self.send_drag_write(command);
                    }
                }
            }
            self.maybe_draw_active();
            return;
        }
        // F18 T5 (S6): the status panel consumes pointer motion while it
        // is open (the audio panel's rule — no island hover churn under
        // a live panel; zero idle cost while closed, there is no timer).
        if self.status_panel_open.is_some() {
            self.maybe_draw_active();
            return;
        }
        let Some(layout) = self.active_layout() else { return };

        if self.slider_drag {
            if let Some(popup) = &layout.popup {
                let v = popup.slider_value_at(x);
                // F13 S3/T1: the shared brightness path also feeds the OSD
                // and pushes the live gamma value (latest-only, paced).
                if self.store_brightness(v) {
                    self.mark_active_dirty();
                }
            }
        }

        let new_hover_hora = render::rect_contains(layout.time_pill, x, y) && !self.slider_drag;
        let new_hover_button = if self.popup_open {
            layout.popup.and_then(|p| p.button_at(x, y))
        } else {
            None
        };
        if new_hover_hora != self.hover_hora || new_hover_button != self.hover_button {
            self.hover_hora = new_hover_hora;
            self.hover_button = new_hover_button;
            self.mark_active_dirty();
        }
        self.maybe_draw_active();
    }

    fn handle_press(&mut self) {
        let (x, y) = self.pointer_pos;
        if self.settings.open {
            // The panel is part of its hosting surface (the bar canvas, or
            // the desktop's own sheet — F17 T2): clicks inside its rect go
            // to the panel controls first; anything else consumes the
            // click and closes it.
            let panel = self.settings_layout();
            if let Some(panel) = panel {
                if render::rect_contains(panel.rect(), x, y) {
                    self.settings_press(x, y);
                    return;
                }
            }
            self.close_settings_panel();
            return;
        }
        if self.menu_requested {
            // A click outside the menu closes it, like the popout.
            self.close_menu();
            return;
        }
        if self.center_open {
            // F9 S4: a click on a row dismisses it, on the switch toggles
            // DND, on the footer clears; anywhere else closes the center.
            let layout = self.active_layout().and_then(|l| l.center.clone());
            if let Some(center) = layout {
                match render::center_hit(&center, x, y) {
                    render::CenterHit::Dnd => {
                        self.set_notification_dnd(!self.notif_dnd);
                        self.redraw_bar();
                    }
                    render::CenterHit::Clear => {
                        self.notif_history.clear();
                        self.notif_unseen = 0;
                        self.set_center_surface_height(0);
                        self.redraw_bar();
                    }
                    render::CenterHit::Row(index) => {
                        self.notif_history.remove(index);
                        let rows = self.notif_history.len().min(render::CENTER_MAX_ROWS);
                        self.set_center_surface_height(rows);
                        self.redraw_bar();
                    }
                    render::CenterHit::None => self.close_notification_center(),
                }
            } else {
                self.close_notification_center();
            }
            return;
        }
        if self.audio_panel_open {
            // F10: a press on the slider starts the drag; mute rows toggle
            // while the device is actionable; anywhere else closes the
            // panel — exactly the center's contract.
            let layout = self.active_layout().and_then(|l| l.audio_panel.clone());
            if let Some(panel) = layout {
                match render::audio_panel_hit(&panel, x, y) {
                    render::AudioPanelHit::Slider => {
                        // S2: an unavailable output never retries — the
                        // disabled control consumes the press silently.
                        if self.audio_state.output.available {
                            // T2 S3: the machine supersedes any held value
                            // of the previous gesture and starts fresh.
                            self.audio_drag
                                .start_drag(render::audio_slider_fraction(x, panel.groove));
                            self.redraw_bar();
                        }
                    }
                    render::AudioPanelHit::MuteOutput => {
                        // The output is never marked stale (R1-1 is about
                        // the mic's privacy; a stale volume is harmless).
                        let row = render::mute_row_display(
                            self.audio_state.output.available,
                            self.audio_state.output.muted,
                            false,
                        );
                        if row.enabled {
                            if let Some(commands) = &self.audio_commands {
                                let _ = commands.send(audio::AudioCommand::ToggleMute(
                                    audio::Device::Output,
                                ));
                            }
                            self.redraw_bar();
                        }
                    }
                    render::AudioPanelHit::MuteMic => {
                        let row = render::mute_row_display(
                            self.audio_state.mic.available,
                            self.audio_state.mic.muted,
                            self.audio_mic_stale,
                        );
                        if row.enabled {
                            if let Some(commands) = &self.audio_commands {
                                let _ = commands.send(audio::AudioCommand::ToggleMute(
                                    audio::Device::Mic,
                                ));
                            }
                            self.redraw_bar();
                        }
                    }
                    render::AudioPanelHit::None => self.close_audio_panel(),
                    // F11 T4: the media card's transport buttons — each
                    // command is built from the EXACT card the visible
                    // frame rendered, capability-gated, never retargeted.
                    render::AudioPanelHit::MediaPrevious => {
                        self.media_panel_press(media_panel::MediaButton::Previous);
                    }
                    render::AudioPanelHit::MediaPlayPause => {
                        self.media_panel_press(media_panel::MediaButton::PlayPause);
                    }
                    render::AudioPanelHit::MediaNext => {
                        self.media_panel_press(media_panel::MediaButton::Next);
                    }
                }
            } else {
                self.close_audio_panel();
            }
            return;
        }
        if self.status_panel_open.is_some() {
            // F18 T5 (S6): a row press routes through the PUBLISHED page
            // layout (fail-closed: only a committed draw routes); inside
            // the card without a row the press is consumed (the popout's
            // rule); anywhere else closes the panel (the audio panel's
            // outside rule).
            let layout = self.active_layout().and_then(|l| l.status_panel.clone());
            if let Some(panel) = layout {
                let row = panel
                    .rows
                    .iter()
                    .find(|row| render::rect_contains(row.rect, x, y));
                match status_panel_press_decision(row.map(|row| &row.slot), x, y, &panel) {
                    StatusPanelPress::Profile { name } => {
                        if let Some(command) = power_profile_switch(&self.power_profiles, &name) {
                            if let Some(commands) = &self.power_commands {
                                let _ = commands.send(command);
                            }
                            self.redraw_bar();
                        }
                    }
                    StatusPanelPress::WifiToggle => {
                        if let Some(state) = &self.wifi {
                            if let Some(commands) = &self.wifi_commands {
                                let _ = commands.send(wifi::WifiCommand::SetEnabled(!state.enabled));
                            }
                        }
                        self.redraw_bar();
                    }
                    StatusPanelPress::BluetoothToggle => {
                        if let Some(state) = &self.bluetooth {
                            if let Some(commands) = &self.bluetooth_commands {
                                let _ = commands.send(bluetooth::BtCommand::SetPowered(!state.powered));
                            }
                        }
                        self.redraw_bar();
                    }
                    StatusPanelPress::BluetoothRow { path } => {
                        self.bluetooth_row_press(&path);
                    }
                    StatusPanelPress::WifiRow { ssid_bytes } => {
                        self.wifi_row_press(WifiEntryHost::Bar(self.status_panel_bar), &ssid_bytes);
                    }
                    StatusPanelPress::WifiEntrySubmit => {
                        self.wifi_entry_submit();
                    }
                    StatusPanelPress::WifiEntryCancel => {
                        // Cancel keeps the panel open (the list returns)
                        // but releases the keyboard and drops the buffer;
                        // the list page's height applies with the redraw.
                        self.wifi_entry_end();
                        self.set_status_panel_surface_height();
                        self.dirty_all();
                        if !self.any_frame_pending() {
                            self.draw();
                        }
                    }
                    StatusPanelPress::Inert => {
                        if !render::rect_contains(panel.rect, x, y) {
                            self.close_status_panel();
                        }
                    }
                }
            } else {
                self.close_status_panel();
            }
            return;
        }
        let Some(layout) = self.active_layout() else { return };

        if self.popup_open {
            if let Some(popup) = &layout.popup {
                if let Some(i) = popup.button_at(x, y) {
                    self.pressed_button = Some(i);
                    return;
                }
                let (gx, gy, gw, gh) = popup.groove;
                let band = popup.handle_r + 4.0;
                if x >= gx && x <= gx + gw && y >= gy - band && y <= gy + gh + band {
                    self.slider_drag = true;
                    // F13 T1 S4: a new gesture — the rig may re-acquire.
                    self.gamma_begin();
                    let v = popup.slider_value_at(x);
                    // F13 S3/T1: the shared brightness path also feeds the
                    // OSD and pushes the live gamma value.
                    if self.store_brightness(v) {
                        self.mark_active_dirty();
                        self.maybe_draw_active();
                    }
                    return;
                }
                // Inside the popout: consumed, nothing closes.
                if render::rect_contains(popup.rect, x, y) {
                    return;
                }
            }
        }

        // F10: the audio chips are routed BEFORE any island-wide hit rect.
        // Modules can share an island ([clock, audio] in a custom list),
        // and time_pill/ws_pill cover the whole island — an audio click
        // there must open the audio panel, never toggle the clock popout
        // or switch a workspace. Both indicators open the same panel (S4).
        if layout.audio.iter().any(|(rect, _)| render::rect_contains(*rect, x, y)) {
            self.open_audio_panel();
            return;
        }
        // F11 S4: the media island opens the SAME control center. Per-item
        // rects, routed before the island-wide pills for the same
        // shared-island reason as the audio chips.
        if layout.media.iter().any(|rect| render::rect_contains(*rect, x, y)) {
            self.open_audio_panel();
            return;
        }
        // F18 T5 (S6): the laptop status icons, routed before any
        // island-wide hit (the audio chips' shared-island rule). Each
        // icon opens its panel — the battery and profile icons share the
        // power page, exactly like the desktop pill's two slots.
        for (rect, slot) in &layout.status {
            if !render::rect_contains(*rect, x, y) {
                continue;
            }
            let kind = match slot {
                render::rail::StatusSlot::Wifi => render::StatusPanelKind::Wifi,
                render::rail::StatusSlot::Bluetooth => render::StatusPanelKind::Bluetooth,
                render::rail::StatusSlot::Battery | render::rail::StatusSlot::PowerProfile => {
                    render::StatusPanelKind::Power
                }
                render::rail::StatusSlot::Speaker | render::rail::StatusSlot::Mic => continue,
            };
            self.open_status_panel(kind);
            return;
        }
        if render::rect_contains(layout.time_pill, x, y) {
            self.set_popup_open(!self.popup_open);
            return;
        }
        // Tray icons: left-click activates the SNI item off the event loop.
        if let Some((_, key)) = layout
            .tray_icons
            .iter()
            .find(|(rect, _)| render::rect_contains(*rect, x, y))
        {
            if let Some(item) = self.tray_items.iter().find(|item| &item.key == key) {
                let _ = self.tray_activator.send(ActivateRequest {
                    service: item.service.clone(),
                    path: item.path.clone(),
                });
            }
            return;
        }
        // F9 S3: the bell chip toggles the notification center.
        if let Some(bell) = layout.bell {
            if render::rect_contains(bell, x, y) {
                self.open_notification_center();
                return;
            }
        }
        if render::rect_contains(layout.ws_pill, x, y) {
            // F7 S2: a chip click switches to that workspace when
            // `[behavior] workspace_click_switch` allows it (default on;
            // keyboard binds stay niri's own).
            if self.bar_config.theme.behavior.workspace_click_switch {
                let output =
                    self.bars.get(self.active_bar).and_then(|bar| bar.output_name.clone());
                let count = self
                    .workspaces
                    .iter()
                    .filter(|ws| output.as_deref().is_none_or(|o| ws.output == o))
                    .count();
                let theme = &self.bar_config.theme;
                let index = ws_chip_index_at(
                    x,
                    layout.ws_pill.0,
                    theme.chip.width,
                    theme.chip.gap,
                    theme.island.ws_padding,
                    count,
                );
                if let Some(index) = index {
                    let ws = horizontal_workspace_focus(output.as_deref(), &self.workspaces, index);
                    if let Some(ws) = ws {
                        // The stable id is positional-free: ONE command
                        // targets the right workspace of its own output
                        // wherever focus sits — no focus-output pairing,
                        // no inter-process race (the T4 verifier fix,
                        // shared with the rail's routing).
                        enqueue_workspace_focus(RailWorkspaceFocus::ById { id: ws });
                    }
                }
            }
            return;
        }
        if layout.app_pill.is_some_and(|r| render::rect_contains(r, x, y)) {
            return; // app island consumes clicks (no actions yet)
        }
        // Bar strip outside any island: the click-catcher closes the popout.
        if self.popup_open {
            self.set_popup_open(false);
        }
    }

    fn handle_release(&mut self) {
        if self.settings.open {
            self.settings_release();
            return;
        }
        // T2 S3: release finalizes the drag — the latest preview commits
        // as the final SetVolume and the confirmation latch arms, exactly
        // once, shared with pointer leave (`finish_audio_drag`).
        if self.audio_panel_open {
            self.finish_audio_drag();
            return;
        }
        if self.slider_drag {
            // F13 T1 S2: the shared seam — the final value applies
            // immediately at release (the old code only re-armed the
            // gammastep debounce flag, so the release value landed up to a
            // tick late — or duplicated).
            self.finish_brightness_drag();
            return;
        }
        if let Some(i) = self.pressed_button.take() {
            let (x, y) = self.pointer_pos;
            let still_inside = self
                .active_layout()
                .and_then(|l| l.popup)
                .is_some_and(|p| p.button_at(x, y) == Some(i));
            if still_inside {
                if i == render::GEAR_BUTTON {
                    self.open_settings_panel();
                } else {
                    run_power_action(i);
                }
            }
        }
    }

    /// Records a config file change; the reload timer fires after the quiet
    /// window.
    fn config_changed(&mut self) {
        self.reload.changed(Instant::now());
        // F17 T19 (S24): the debounced reload's only wake — the timer is
        // parked until a real change and re-arms at the remaining quiet
        // window while the burst continues (the old 300ms poll's exact
        // latency, without the permanent poll).
        if self.config_path.is_some() {
            self.arm_reload_timer(RELOAD_QUIET);
        }
    }

    /// F17 T19 (S24): arms (or re-arms) the parked reload debounce at `at`
    /// from now. One source, re-inserted: the old registration is removed
    /// first, so a change burst can never stack deadlines. The closure's
    /// machine mirrors the old always-armed tick: Fire applies, Waiting
    /// re-arms at the remainder, Idle parks (Drop).
    fn arm_reload_timer(&mut self, at: Duration) {
        let Some(handle) = self.loop_handle.clone() else {
            return;
        };
        if let Some(token) = self.reload_timer.take() {
            handle.remove(token);
        }
        let token = handle.insert_source(Timer::from_duration(at), |deadline, (), state: &mut Shell| {
            state.reload_timer = None;
            match state.reload.tick(deadline, RELOAD_QUIET) {
                ReloadTick::Fire => state.reload_config(),
                ReloadTick::Waiting(remaining) => {
                    state.arm_reload_timer(remaining.max(Duration::from_millis(10)));
                }
                ReloadTick::Idle => {}
            }
            // One-shot: every continuation above re-armed its own source;
            // an idle fire parks (no deadline, no wakeups).
            TimeoutAction::Drop
        });
        self.reload_timer = token.ok();
    }

    /// F17 T19 (S24): records a settings edit and wakes the parked
    /// settings-save debounce (the write lands after the quiet window,
    /// exactly like the old 300ms poll, without the permanent poll).
    fn settings_save_changed(&mut self) {
        self.settings.save.changed(Instant::now());
        self.arm_settings_save_timer(SETTINGS_SAVE_QUIET);
    }

    /// F17 T19 (S24): arms (or re-arms) the parked settings-save debounce
    /// at `at` from now (the reload timer's mirror; see the arm above).
    fn arm_settings_save_timer(&mut self, at: Duration) {
        let Some(handle) = self.loop_handle.clone() else {
            return;
        };
        if let Some(token) = self.settings_save_timer.take() {
            handle.remove(token);
        }
        let token = handle.insert_source(Timer::from_duration(at), |deadline, (), state: &mut Shell| {
            state.settings_save_timer = None;
            match state.settings.save.tick(deadline, SETTINGS_SAVE_QUIET) {
                ReloadTick::Fire => state.flush_settings_write(),
                ReloadTick::Waiting(remaining) => {
                    state.arm_settings_save_timer(remaining.max(Duration::from_millis(10)));
                }
                ReloadTick::Idle => {}
            }
            TimeoutAction::Drop
        });
        self.settings_save_timer = token.ok();
    }

    /// Re-reads the watched config and swaps it in atomically.
    ///
    /// A candidate that fails to parse or evaluate is rejected whole: the
    /// running config stays (never blank, never partial, never a crash).
    fn reload_config(&mut self) {
        let Some(path) = self.config_path.clone() else {
            return;
        };
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(err) => {
                eprintln!("oh-shell: cannot read {path}: {err}; keeping the running config");
                return;
            }
        };
        match watch::try_reload(&source, eval_bar_config) {
            Ok(config) => self.apply_config(config),
            Err(err) => eprintln!("oh-shell: {err}; keeping the running config"),
        }
    }

    /// Swaps a fully evaluated config in and repaints at once.
    fn apply_config(&mut self, config: render::BarConfig) {
        let height_changed = config.theme.bar_height != self.bar_height;
        let desktop_before = self.desktop_enabled();
        self.bar_config = config;
        self.bar_height = self.bar_config.theme.bar_height;
        // F17 T14: the notification daemon follows the gate live — a
        // settings toggle from off to on spawns it without a restart
        // (the takeover rule handles an already-running daemon; the
        // on→off direction keeps serving, like the banner's own gate).
        if self.bar_config.theme.notifications.enabled {
            self.enable_notification_daemon();
        }
        // F17 T14: a classic-bar shell holds no toasts — a style switch
        // through the settings panel clears the mirror so re-entering
        // the desktop never resurrects stale popups (the daemon's own
        // stack stays the truth; its expiry Hides consume silently).
        if self.desktop_frames.is_empty() {
            self.notifs_toasts.clear();
        }
        // F10: a reload may add or remove the audio module; the backend
        // follows the slots (spawn/stop live, no restart).
        self.sync_audio_backend();
        // F11: a reload may add or remove the media module too; the
        // backend follows the slots the same way (spawn/stop live).
        self.sync_media_backend();
        // F13: a reload may swap the theme — the OSD pill repaints with the
        // now-active one on its next frame.
        self.sync_osd_theme();
        // Live behavior switch (F6 T4): flipping it off must restore every
        // hidden bar now — update_auto_hidden short-circuits when disabled
        // and would otherwise leave bars collapsed forever.
        self.auto_hide_enabled = self.bar_config.theme.behavior.auto_hide;
        if !self.auto_hide_enabled {
            for idx in 0..self.bars.len() {
                if let Some(bar) = self.bars.get_mut(idx) {
                    bar.auto_hidden = false;
                    bar.revealed = false;
                }
                self.sync_bar_geometry(idx);
            }
        }
        // Reconcile per-output surfaces with [output."NAME"] enabled,
        // live. Desktop mode (F15 T4) reconciles strip sets; the horizontal
        // bars reconcile only when the desktop profile is off — under the
        // desktop there are no bars, and creating them here would put a
        // bar_height exclusive zone back on top of the rail's reservation.
        // The bar hosting the open panel is spared until the panel closes:
        // it is the only canvas the toggles live in, and removing it here
        // would strand the user mid-toggle (and kill the shell at zero
        // bars). close_settings_panel re-checks and removes it then.
        let doc_outputs = self.bar_config.document.outputs.clone();
        let pin = std::env::var("OH_SHELL_OUTPUT").ok();
        let enabled_outputs: Vec<wl_output::WlOutput> = self
            .output_state
            .outputs()
            .filter(|o| {
                let name = self.output_state.info(o).and_then(|i| i.name);
                output_in_reload(name.as_deref(), pin.as_deref(), &doc_outputs)
            })
            .collect();
        if self.desktop_enabled() {
            if !desktop_before {
                // The profile switched on live: retire the horizontal bars
                // first — their exclusive zone would stack onto the rail's.
                while !self.bars.is_empty() {
                    self.remove_bar(self.bars.len() - 1, false);
                }
            }
            if !self.desktop_frames.is_empty() {
                // Knob reload (rail width, frame, tokens): same surfaces,
                // re-asserted placement, one redraw each. Screen changes
                // arrive through the configure adoption instead — or, when
                // wl_output speaks late, through the reported size here.
                // Recreate needs the shell's handles.
                let layer_shell = self.layer_shell.as_ref();
                for frame in &mut self.desktop_frames {
                    let reported = frame
                        .output()
                        .and_then(|o| self.output_state.info(o))
                        .and_then(|info| output_screen_size(&info));
                    // The shared event decision, associated-frame case:
                    // reconcile to a differing report, else keep the plan.
                    let screen = frame_event_plan(
                        FrameEvent::OutputUpdate,
                        true,
                        frame.screen(),
                        reported,
                    )
                    .reload
                    .unwrap_or_else(|| frame.screen());
                    frame.reload(
                        &self.bar_config,
                        screen,
                        self.scale,
                        layer_shell,
                        &self.shm,
                        &self.qh,
                    );
                }
            }
            // Reconcile per-output strip sets, like the bars below. The
            // OH_SHELL_OUTPUT pin applies here too (never create a set for
            // an output the pin excludes).
            let existing: Vec<Option<String>> = self
                .desktop_frames
                .iter()
                .map(|frame| frame.output_name().map(str::to_string))
                .collect();
            let mut i = self.desktop_frames.len();
            while i > 0 {
                i -= 1;
                let name =
                    self.desktop_frames.get(i).and_then(|frame| frame.output_name().map(str::to_string));
                if !output_in_reload(name.as_deref(), pin.as_deref(), &doc_outputs) {
                    self.remove_desktop_frame(i);
                }
            }
            for output in &enabled_outputs {
                let name = self.output_state.info(output).and_then(|i| i.name);
                let taken = existing.contains(&name) || (name.is_some() && existing.contains(&None));
                if !taken {
                    if let (Some(compositor), Some(layer_shell)) =
                        (self.compositor.as_ref(), self.layer_shell.as_ref())
                    {
                        let _ = create_desktop_frame(
                            &mut self.desktop_frames,
                            &self.output_state,
                            &self.shm,
                            self.scale,
                            &self.bar_config,
                            &self.qh,
                            compositor,
                            layer_shell,
                            Some(output),
                        );
                    }
                }
            }
        } else {
            if desktop_before {
                // The desktop-hosted settings panel dies with its profile
                // (L8 S3 #10): close it through the REAL teardown even
                // when the frame set is already empty — a later style
                // switch must never skip its teardown.
                if self.settings.desktop_layout.is_some() {
                    self.close_desktop_settings();
                }
                if !self.desktop_frames.is_empty() {
                    // The profile switched off live: unmap the strips (their
                    // proxies cannot be destroyed) and hand the screen back to
                    // the bar path — the reconciliation below recreates bars.
                    for origin in 0..self.desktop_frames.len() {
                        self.wallpaper_worker.cancel_previews(origin);
                    }
                    for frame in &mut self.desktop_frames {
                        frame.hide();
                    }
                    self.desktop_frames.clear();
                    // The classic bar owns the screen now: the panels are
                    // gone WITH their frames, so the drawer-drive
                    // reconcile can no longer observe the removal — the
                    // discovery must be stopped HERE (the same rule the
                    // frame-removal path follows below).
                    self.reconcile_bluetooth_scan();
                }
                self.launcher_owner = None;
                self.destroy_launcher_surface();
            }
            let mut i = self.bars.len();
            while i > 0 {
                i -= 1;
                let name = self.bars.get(i).and_then(|bar| bar.output_name.clone());
                let disabled = !output_enabled_in_config(&doc_outputs, name.as_deref());
                if disabled && !(self.settings.open && i == self.popup_bar) {
                    self.remove_bar(i, false);
                }
            }
            let existing: Vec<Option<String>> =
                self.bars.iter().map(|bar| bar.output_name.clone()).collect();
            for output in enabled_outputs {
                let name = self.output_state.info(&output).and_then(|i| i.name);
                // An unnamed bar may still be that output pending surface_enter.
                let taken = existing.contains(&name) || (name.is_some() && existing.contains(&None));
                if !taken {
                    if let (Some(compositor), Some(layer_shell)) =
                        (self.compositor.as_ref(), self.layer_shell.as_ref())
                    {
                        let _ = create_bar(
                            &mut self.bars,
                            &self.shm,
                            self.bar_height,
                            self.scale,
                            &self.output_state,
                            &self.qh,
                            compositor,
                            layer_shell,
                            Some(&output),
                        );
                    }
                }
            }
        }
        self.dirty_all();
        if height_changed {
            // The surface size is part of the config: reconfigure and let the
            // compositor's configure redraw at the new height. Heights are
            // PER BAR (verifier final block): the grown canvas belongs to
            // the single bar hosting an open surface — a reload with the
            // audio panel open must not grow every bar, because close
            // restores only the host and would strand the rest at the
            // grown size. sync_bar_geometry is the authoritative per-bar
            // target + zone, shared with every other geometry path.
            for idx in 0..self.bars.len() {
                self.sync_bar_geometry(idx);
            }
        } else if !self.any_frame_pending() {
            self.draw();
        }
        // A knob-only reload under the desktop must repaint even when the
        // bar-height branch ran (there are no bars to sync); any_frame_pending
        // only tracks bars, so it is always false under the desktop. F15 T5:
        // the same tail re-drives the drawer bridge (Reload routes here, a
        // live profile switch included): `frame.reload` re-adopted the
        // motion timings and the fresh config re-measures the boxes, so
        // the strips re-plan over them; idle drawers re-plan nothing and
        // arm no timer.
        if model_event_drawer_drive(self.desktop_frames.len(), DrawerModelEvent::Reload)
            && !self.any_frame_pending()
        {
            // F16 T4: a reload is a close path for the typed launcher —
            // the fresh config re-measures everything and no half-typed
            // drawer may keep a keyboard grab under new rules, so every
            // frame's launcher retires first (the drive's choke point
            // clears the query and re-asserts the None reservation); the
            // other drawers keep their preserved state (T5's contract).
            let now = self.desktop_now();
            for frame in &mut self.desktop_frames {
                if frame.drawers().is_open(desktop::drawer::Drawer::Launcher) {
                    frame
                        .drawers_mut()
                        .close_direct(desktop::drawer::Drawer::Launcher, now);
                }
            }
            self.draw_desktop();
            self.apply_desktop_drawers();
        }
        // A reload can come from the panel's own write: refresh the displayed
        // values so a pending edit clears once the running config caught up,
        // and repaint the panel's host (bar canvas or the desktop's sheet).
        if self.settings.open {
            self.refresh_settings_view();
            self.redraw_settings_host();
        }
    }

    /// Applies one DBusMenu event (push-driven from the menu worker).
    fn handle_menu_event(&mut self, event: menu::MenuEvent) {
        // F16 T3/S10: a tray-menu popout's fetch lands in its frame's page,
        // never in the floating popup. The target routes only while its
        // popout is still the one that asked and the answer comes from the
        // menu identity that asked (a switched-away or re-registered
        // fetch is dropped).
        if let (Some((index, key, service, path)), menu::MenuEvent::Updated(tree)) =
            (self.popout_menu_target.clone(), &event)
        {
            let now = self.desktop_now();
            let Some(frame) = self.desktop_frames.get_mut(index) else {
                return;
            };
            let outcome = frame.set_tray_menu(&key, (&service, &path), tree.clone());
            let mut converted = false;
            if outcome == crate::desktop::window::TrayMenuAdoption::Adopted {
                frame.drawers_mut().set_popout_ready(true, now);
                trace::hover_line(|| {
                    format!("[hover] menu adopted key={key} service={service} path={path}")
                });
            } else if outcome == crate::desktop::window::TrayMenuAdoption::Empty {
                // No menu, no popout: never an empty box. S14: the live
                // updater's menu is PERMANENTLY empty (root children-display,
                // zero children, AboutToShow=false) — remember the identity
                // (the rail decision routes the tip from now on) and convert
                // the open popout to the item's title tip at once, so the
                // hover still answers.
                let title = self.tray_items.iter().find(|item| item.key == key).map(|item| {
                    if item.title.is_empty() { item.id.clone() } else { item.title.clone() }
                });
                frame.drawers_mut().note_tray_menu_empty(&service, &path);
                converted = title
                    .map(|title| frame.fallback_tray_menu_to_tip(&key, &title, now))
                    .unwrap_or_else(|| {
                        // The item vanished mid-fetch: nothing to show.
                        frame.reset_popout_routing();
                        false
                    });
                trace::hover_line(|| {
                    format!(
                        "[hover] menu empty key={key} service={service} path={path} converted={converted}"
                    )
                });
            }
            if outcome == crate::desktop::window::TrayMenuAdoption::Adopted || converted {
                // Re-plan and arm the pace: the box opens from zero now
                // (the tip conversion drives the same drawer sync, which
                // also retires the worker watch — no TrayMenu is live).
                self.apply_desktop_drawers();
            } else if outcome == crate::desktop::window::TrayMenuAdoption::Empty {
                // Refused with nothing to show: still retire the watch
                // through the sync (no TrayMenu is live any more).
                self.sync_popout_menu_state();
            }
            return;
        }
        if !self.menu_requested {
            return; // a closed menu's watch may still emit
        }
        match event {
            menu::MenuEvent::Updated(tree) => self.show_menu(&tree),
            menu::MenuEvent::Clicked(id) => {
                // The app asked to activate an item (accessibility/keyboard):
                // forward it as a click and close, like a pointer click.
                self.menu_worker.click(id);
                self.close_menu();
            }
        }
    }

    /// Lays out `tree` near the click point, clamps it to the output and shows
    /// the popup, reconfiguring only when its size changed.
    fn show_menu(&mut self, tree: &menu::MenuTree) {
        let bounds = self.output_size();
        let layout = render::layout_menu(
            &mut self.engine,
            tree,
            self.menu_origin,
            bounds,
            &self.bar_config.theme,
        );
        let size = (layout.size.0.ceil() as u32, layout.size.1.ceil() as u32);
        if size.0 == 0 || size.1 == 0 {
            return;
        }
        let origin = (layout.origin.0.round(), layout.origin.1.round());
        self.menu = Some(layout);
        if !self.ensure_menu_surface() {
            return;
        }
        let Some(layer) = self.menu_layer.as_ref() else {
            return;
        };
        layer.set_margin(origin.1 as i32, 0, 0, origin.0 as i32);
        let needs_configure = self.menu_configured != Some(size);
        if needs_configure {
            layer.set_size(size.0, size.1);
            // The compositor answers with a configure.
            desktop::window::commit_checked(layer, Anchor::TOP | Anchor::LEFT, size);
        }
        if !needs_configure {
            self.draw_menu();
        }
    }

    /// Creates the menu layer surface and its shm pool on first use.
    ///
    /// sctk offers no way to destroy a layer surface, so it is created once and
    /// reused (unmapped on close) for the life of the process.
    fn ensure_menu_surface(&mut self) -> bool {
        let (width, height) = match self.menu.as_ref() {
            Some(layout) => (layout.size.0.ceil() as u32, layout.size.1.ceil() as u32),
            None => return false,
        };
        if self.menu_layer.is_none() {
            let (Some(compositor), Some(layer_shell)) =
                (&self.compositor, &self.layer_shell)
            else {
                return false;
            };
            let surface = compositor.create_surface(&self.qh);
            let layer = layer_shell.create_layer_surface(
                &self.qh,
                surface,
                Layer::Top,
                Some("oh-shell-menu"),
                self.target_output.as_ref(),
            );
            self.menu_layer = Some(layer);
        }
        // Re-assert the geometry state on every open: an unmap makes the
        // compositor forget anchor and margins — and the pending layer too
        // (S22), so a menu remapping without set_layer opens at the
        // Background default, under the windows. Creation and re-open run
        // through this same block, so both carry the complete state.
        if let Some(layer) = self.menu_layer.as_ref() {
            layer.set_layer(Layer::Top);
            layer.set_anchor(Anchor::TOP | Anchor::LEFT);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_exclusive_zone(-1);
        }
        let needed = width as usize
            * height as usize
            * 4
            * MENU_POOL_SLOTS as usize
            * self.scale as usize;
        if self.menu_pool.is_none() || self.menu_pool_size < needed {
            match SlotPool::new(needed, &self.shm) {
                Ok(pool) => {
                    self.menu_pool = Some(pool);
                    self.menu_pool_size = needed;
                }
                Err(err) => {
                    eprintln!("oh-shell menu: cannot create menu pool: {err}");
                    return false;
                }
            }
        }
        true
    }

    /// Renders the open menu into its own shm pool and commits it.
    fn draw_menu(&mut self) {
        let Some(layout) = self.menu.clone() else {
            return;
        };
        let Some(layer) = self.menu_layer.clone() else {
            return;
        };
        let Some(pool) = self.menu_pool.as_mut() else {
            return;
        };

        let scale = self.scale;
        let wanted = (layout.size.0.ceil() as u32, layout.size.1.ceil() as u32);
        if self
            .menu_configured
            .is_some_and(|configured| configured != wanted)
        {
            // The surface still has the old size: a configure for the new one
            // is on its way and will draw.
            return;
        }
        // The compositor's configure is authoritative for the surface size;
        // the layout size is the fallback before the first configure.
        let (logical_w, logical_h) = self.menu_configured.unwrap_or(wanted);
        let width = logical_w * scale;
        let height = logical_h * scale;
        let stride = (width * 4) as i32;
        let (buffer, canvas) = match pool.create_buffer(
            width as i32,
            height as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(buffer) => buffer,
            Err(err) => {
                eprintln!("oh-shell menu: cannot create menu buffer: {err}");
                return;
            }
        };
        let Some(mut pixmap) = tiny_skia::Pixmap::new(width, height) else {
            return;
        };
        render::draw_menu(
            &mut pixmap,
            &mut self.engine,
            &layout,
            self.menu_hover,
            &self.bar_config.theme,
            scale as f32,
        );
        render::rgba_to_bgra(pixmap.data(), canvas);

        layer.wl_surface().set_buffer_scale(scale as i32);
        layer
            .wl_surface()
            .damage_buffer(0, 0, width as i32, height as i32);
        if let Err(err) = buffer.attach_to(layer.wl_surface()) {
            eprintln!("oh-shell menu: cannot attach menu buffer: {err}");
            return;
        }
        desktop::window::commit_checked(&layer, Anchor::TOP | Anchor::LEFT, (logical_w, logical_h));
    }

    /// Highlights the menu row under the pointer.
    fn menu_move(&mut self, x: f32, y: f32) {
        let hover = self
            .menu
            .as_ref()
            .and_then(|menu| menu.row_at(x, y))
            .map(|row| row.id);
        if hover != self.menu_hover {
            self.menu_hover = hover;
            self.draw_menu();
        }
    }

    /// Activates the menu row under the pointer: a leaf sends its DBusMenu
    /// click and closes the popup, a submenu parent only shows its children.
    fn menu_press(&mut self, x: f32, y: f32) {
        let Some(row) = self.menu.as_ref().and_then(|menu| menu.row_at(x, y)).cloned()
        else {
            return;
        };
        if !row.enabled || row.submenu {
            return;
        }
        self.menu_worker.click(row.id);
        self.close_menu();
    }

    /// Closes the tray menu popup and stops its signal watch.
    fn close_menu(&mut self) {
        let was_open = self.menu_requested || self.menu.is_some();
        self.menu_requested = false;
        self.menu = None;
        self.menu_hover = None;
        // After an unmap the compositor forgets the configured size: the
        // next open must re-negotiate it or its first commit is a width-0
        // protocol error that kills the event loop.
        self.menu_configured = None;
        if !was_open {
            return;
        }
        self.menu_worker.close();
        if let Some(layer) = &self.menu_layer {
            // Park 1x1 so the next open is always a state change for the
            // compositor.
            layer.set_size(1, 1);
            layer.wl_surface().attach(None, 0, 0);
            desktop::window::commit_checked(layer, Anchor::TOP | Anchor::LEFT, (1, 1));
        }
    }

    /// Right-click on a tray icon: opens its DBusMenu, when it has one.
    fn open_tray_menu(&mut self, key: &str) {
        if !tray_menu_enabled(&self.bar_config.document) {
            return;
        }
        self.close_menu();
        self.close_settings_panel();
        let Some(item) = self.tray_items.iter().find(|item| item.key == key) else {
            return;
        };
        let Some(path) = item.menu.clone() else {
            return;
        };
        let service = item.service.clone();
        // The popout and the menu are both top-layer popups: never both.
        self.set_popup_open(false);
        self.menu_origin = self.pointer_pos;
        self.menu_requested = true;
        self.menu_hover = None;
        self.menu_worker.open(service, path);
    }

    /// Right button: a tray icon opens its menu, anywhere else closes one.
    fn handle_right_press(&mut self) {
        if self.settings.open {
            // Outside/inside the panel, a right click dismisses it and is
            // consumed, like the popout.
            self.close_settings_panel();
            return;
        }
        let (x, y) = self.pointer_pos;
        let tray_key = self.active_layout().and_then(|layout| {
            layout
                .tray_icons
                .iter()
                .find(|(rect, _)| render::rect_contains(*rect, x, y))
                .map(|(_, key)| key.clone())
        });
        match tray_key {
            Some(key) => self.open_tray_menu(&key),
            None => self.close_menu(),
        }
    }

    // --- settings panel (F4 T3) ---

    /// Opens the settings panel from the popout gear, growing the bar surface
    /// to strip + panel (the same set_size/commit path a bar-height change
    /// uses; the exclusive zone stays at the running bar height).
    /// The panel's draw model, shared by the bar-canvas host and the
    /// desktop's own surface (F17 T2).
    fn settings_model(&self) -> Option<render::SettingsModel> {
        self.settings.open.then(|| render::SettingsModel {
            state: self.settings.view,
            selected_theme: self.settings.selected_theme,
            hover_swatch: self.settings.hover_swatch,
            output_bars: self.settings.output_bars.clone(),
        })
    }

    fn open_settings_panel(&mut self) {
        // F17 T2: under the framed desktop the panel rides its own layer
        // surface (the gear in the rail); there is no bar to grow.
        if self.desktop_enabled() {
            let index = self.settings_frame_index.unwrap_or(0);
            self.open_desktop_settings(index);
            return;
        }
        self.close_menu();
        // F10 (verifier advisory): reciprocal guard — the settings panel
        // and the audio panel share the host surface, never both.
        if self.audio_panel_open {
            self.close_audio_panel();
        }
        self.popup_open = false;
        self.hover_button = None;
        self.hover_hora = false;
        self.settings.open = true;
        self.settings.drag = None;
        self.refresh_settings_view();
        self.popup_bar = self.active_bar;
        // The panel must render even if the bar was auto-hidden: clear the
        // collapse flag or draw_bar_surface paints a transparent canvas.
        if let Some(bar) = self.bars.get_mut(self.popup_bar) {
            bar.auto_hidden = false;
            bar.revealed = false;
        }
        self.mark_active_dirty();
        if let Some(bar) = self.bars.get_mut(self.popup_bar) {
            let h = render::settings_surface_height(self.settings.output_bars.len());
            bar.layer.set_size(0, h);
            // R3-2: track the request; the configure may lag it.
            if desktop::window::commit_checked(&bar.layer, Anchor::TOP | Anchor::LEFT | Anchor::RIGHT, (0, h)) {
                bar.requested.record_height(h);
            }
        }
    }

    /// F8 S1: after a tall surface (settings panel or popout) closes, hand
    /// the freed heap pages back to the OS (glibc otherwise retains them,
    /// holding ~2 MB) and schedule the shm pool swap back to the bar
    /// canvas: once the taller canvas touched the pool's pages they stay
    /// resident until the pool itself is replaced. draw() consumes the
    /// shrink before its next buffer allocation.
    fn schedule_pool_shrink_and_trim(&mut self, idx: usize) {
        if let Some(bar) = self.bars.get_mut(idx) {
            let need =
                bar_canvas_pool_bytes(bar.width, self.scale, self.bar_height, POOL_SLOTS);
            if bar.pool.len() > need {
                bar.pending_pool_shrink = Some(need);
            }
        }
        unsafe {
            libc::malloc_trim(0);
        }
    }

    /// Opens the panel on the framed desktop (F17 T2): the gear in the
    /// rail is the discoverable entry, and the panel rides its own
    /// top-layer sheet — no bar exists to host it. Drawers close first
    /// (modal exclusivity; the engaged launcher holds the keyboard).
    fn open_desktop_settings(&mut self, index: usize) {
        self.close_menu();
        if self.audio_panel_open {
            self.close_audio_panel();
        }
        let now = self.desktop_now();
        for frame in &mut self.desktop_frames {
            let drawers = frame.drawers_mut();
            for drawer in desktop::drawer::Drawer::ALL {
                if drawers.is_open(drawer) {
                    drawers.close_direct(drawer, now);
                }
            }
        }
        self.apply_desktop_drawers();
        let Some(frame) = self.desktop_frames.get(index) else {
            return;
        };
        let output = frame.output().cloned();
        let output_name = frame.output_name().map(str::to_string);
        let bounds = self.frame_bounds(index);
        self.settings.open = true;
        self.settings.drag = None;
        self.refresh_settings_view();
        let standalone = render::layout_standalone_settings_panel(bounds, &self.settings.output_bars);
        let (x, size) = (standalone.x, standalone.size);
        self.settings.desktop_layout = Some(standalone.layout);
        self.settings_frame_index = Some(index);
        if !self.ensure_settings_surface(
            output.as_ref(),
            output_name.as_deref(),
            x,
            size,
        ) {
            // No surface is possible only without compositor/layer-shell
            // or shm: leave the state consistent and closed — never a
            // phantom panel.
            self.settings.desktop_layout = None;
            self.settings_frame_index = None;
            self.settings.open = false;
        }
        self.draw_desktop_settings();
    }

    /// The panel's output bounds: the logical screen size the hosting
    /// frame's output reports, the frame's own plan as the fallback.
    fn frame_bounds(&self, index: usize) -> (f32, f32) {
        self.desktop_frames
            .get(index)
            .and_then(|frame| {
                frame
                    .output()
                    .and_then(|output| self.output_state.info(output))
                    .and_then(|info| output_screen_size(&info))
            })
            .map(|(width, height)| (width as f32, height as f32))
            .unwrap_or_else(|| {
                self.desktop_frames
                    .get(index)
                    .map_or((1440.0, 900.0), |frame| {
                        let (width, height) = frame.screen();
                        (width as f32, height as f32)
                    })
            })
    }

    /// Creates the desktop panel's layer surface and its shm pool on first
    /// use; re-asserts the COMPLETE creation state (layer, anchor, margins,
    /// zone, keyboard — the one function both creation and re-arm run) and
    /// re-negotiates the size on every open (close_menu's rule — an unmap
    /// makes the compositor forget, the layer included: S22). The sheet is
    /// output-bound: a different frame's gear REBINDS it (L8 S3 #9) — the
    /// parked proxy of the old output is dropped, never reused across
    /// monitors.
    fn ensure_settings_surface(
        &mut self,
        output: Option<&wl_output::WlOutput>,
        output_name: Option<&str>,
        x: f32,
        size: (f32, f32),
    ) -> bool {
        let (Some(compositor), Some(layer_shell)) = (&self.compositor, &self.layer_shell) else {
            return false;
        };
        if settings_layer_needs_rebind(self.settings_layer_output.as_deref(), output_name) {
            // Park the old sheet before dropping the proxy: the server
            // surface survives at 1x1, invisible and handler-less (the
            // proxy's events die with the value), while the fresh sheet
            // binds to the pressed frame's output.
            if let Some(old) = self.settings_layer.take() {
                old.set_size(1, 1);
                old.wl_surface().attach(None, 0, 0);
                desktop::window::commit_checked(&old, Anchor::TOP, (1, 1));
            }
            self.settings_layer_output = None;
            self.settings_configured = None;
            self.settings_parked = false;
        }
        if self.settings_layer.is_none() {
            let surface = compositor.create_surface(&self.qh);
            let layer = layer_shell.create_layer_surface(
                &self.qh,
                surface,
                Layer::Top,
                Some("oh-shell-settings"),
                output,
            );
            self.settings_layer = Some(layer);
            self.settings_layer_output = output_name.map(str::to_string);
        }
        let wanted = (size.0.ceil().max(1.0) as u32, size.1.ceil().max(1.0) as u32);
        if let Some(layer) = self.settings_layer.as_ref() {
            // F17 T6 S5: the plan for this reuse — a close parked the
            // sheet (unmapped), so the reopen re-arms the compositor's
            // configure handshake with a fresh null commit before the
            // resize; a bare resize commit on a parked surface relies on
            // compositor-specific remap behavior and is what died on the
            // live test's second gear press.
            let rearm = self.settings_parked;
            let steps =
                settings_sheet_requests(self.settings_parked, self.settings_configured, wanted);
            if rearm {
                self.settings_parked = false;
                self.settings_configured = None;
            }
            // The interpreter tracks the pending state exactly like the
            // compositor does, so every commit is validated against what
            // it really carries (never against a stale assumption).
            let mut pending = (Anchor::TOP, (0u32, 0u32));
            for step in steps {
                match step {
                    SheetStep::CreationState => {
                        // The COMPLETE creation state, fresh surface or
                        // re-arm alike (S22): smithay's unmap reset drops
                        // the pending layer too, so a sheet remapping
                        // without set_layer opens at the Background
                        // default — under the windows.
                        layer.set_layer(Layer::Top);
                        layer.set_anchor(Anchor::TOP);
                        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
                        layer.set_exclusive_zone(-1);
                        // The surface IS the panel: centered like the bar
                        // path's sheet via the left margin, a hand's width
                        // below the top.
                        layer.set_margin(SETTINGS_TOP_MARGIN, 0, 0, x.round() as i32);
                        pending.0 = Anchor::TOP;
                    }
                    SheetStep::Size(w, h) => {
                        layer.set_size(w, h);
                        pending.1 = (w, h);
                        // The old configure describes a size this open is
                        // about to replace: never draw from it.
                        self.settings_configured = None;
                    }
                    SheetStep::AttachNone => {
                        layer.wl_surface().attach(None, 0, 0);
                    }
                    SheetStep::Commit => {
                        desktop::window::commit_checked(layer, pending.0, pending.1);
                    }
                }
            }
        }
        let needed =
            wanted.0 as usize * wanted.1 as usize * 4 * SETTINGS_POOL_SLOTS as usize
                * self.scale as usize;
        if self.settings_pool.is_none() || self.settings_pool_size < needed {
            match SlotPool::new(needed, &self.shm) {
                Ok(pool) => {
                    self.settings_pool = Some(pool);
                    self.settings_pool_size = needed;
                }
                Err(err) => {
                    eprintln!("oh-shell settings: cannot create the panel pool: {err}");
                    return false;
                }
            }
        }
        true
    }

    /// Closes the desktop-hosted panel: unmap (park 1x1, detach) and a
    /// full state reset, so no surface and no pending edit survive the
    /// close — and the bar path can reopen the panel from its gear.
    fn close_desktop_settings(&mut self) {
        self.settings.open = false;
        self.settings.drag = None;
        self.settings.hover_swatch = None;
        self.settings.desktop_layout = None;
        self.settings_frame_index = None;
        self.settings_configured = None;
        // F17 T19 (S24): the sheet's shm pool goes with the close (the
        // launcher close's rule). The next open re-creates it at the size
        // it needs; idle PSS stops carrying the sheet's buffer pages.
        self.settings_pool = None;
        self.settings_pool_size = 0;
        unsafe {
            libc::malloc_trim(0);
        }
        if let Some(layer) = &self.settings_layer {
            // Park 1x1 so the next open is always a state change for the
            // compositor (close_menu's rule). The commit rides the
            // re-asserted 1x1 + the sheet's top anchor — after the
            // unmap the compositor resets its pending state to the
            // defaults, so the reopen re-arms with a valid state (L32).
            layer.set_size(1, 1);
            layer.wl_surface().attach(None, 0, 0);
            desktop::window::commit_checked(layer, Anchor::TOP, (1, 1));
            // The sheet is now unmapped: the next open runs the fresh
            // map cycle (F17 T6 S5).
            self.settings_parked = true;
        }
    }

    /// Renders the desktop-hosted panel into its own shm pool and commits
    /// it (draw_menu's transport, the panel's own painter).
    fn draw_desktop_settings(&mut self) {
        let Some(layout) = self.settings.desktop_layout.clone() else {
            return;
        };
        let Some(layer) = self.settings_layer.clone() else {
            return;
        };
        let Some(model) = self.settings_model() else {
            return;
        };
        let Some(pool) = self.settings_pool.as_mut() else {
            return;
        };
        let scale = self.scale;
        let wanted = (layout.size.0.ceil() as u32, layout.size.1.ceil() as u32);
        // L8 S3 #4: a buffer may attach only after a configure that
        // matches the request — on the first open AND on every remap, the
        // configure handler is the draw license.
        let Some((logical_w, logical_h)) = settings_draw_size(self.settings_configured, wanted)
        else {
            return;
        };
        let width = logical_w * scale;
        let height = logical_h * scale;
        let stride = (width * 4) as i32;
        let (buffer, canvas) = match pool.create_buffer(
            width as i32,
            height as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(buffer) => buffer,
            Err(err) => {
                eprintln!("oh-shell settings: cannot create the panel buffer: {err}");
                return;
            }
        };
        let Some(mut pixmap) = tiny_skia::Pixmap::new(width, height) else {
            return;
        };
        render::draw_settings_panel(
            &mut pixmap,
            &mut self.engine,
            &layout,
            &model,
            &self.bar_config.theme,
            scale as f32,
        );
        render::rgba_to_bgra(pixmap.data(), canvas);

        layer.wl_surface().set_buffer_scale(scale as i32);
        layer
            .wl_surface()
            .damage_buffer(0, 0, width as i32, height as i32);
        if let Err(err) = buffer.attach_to(layer.wl_surface()) {
            eprintln!("oh-shell settings: cannot attach the panel buffer: {err}");
            return;
        }
        desktop::window::commit_checked(&layer, Anchor::TOP, (logical_w, logical_h));
    }

    /// Repaints whichever surface hosts the open panel (F17 T2): the
    /// desktop's own sheet, or the classic bar's canvas.
    fn redraw_settings_host(&mut self) {
        if self.settings.desktop_layout.is_some() {
            self.draw_desktop_settings();
        } else {
            self.mark_active_dirty();
            self.maybe_draw_active();
        }
    }

    /// Closes the panel; the bar surface shrinks back to the running height.
    fn close_settings_panel(&mut self) {
        if !self.settings.open {
            return;
        }
        // F17 T2: the desktop's own surface closes through its teardown
        // (unmap + state reset); the bar path below is not involved.
        if self.settings.desktop_layout.is_some() {
            self.close_desktop_settings();
            return;
        }
        self.settings.open = false;
        self.settings.drag = None;
        self.settings.hover_swatch = None;
        self.mark_active_dirty();
        // Verifier final block: height AND exclusive zone together, like
        // every other close.
        self.sync_bar_geometry(self.popup_bar);
        // Hand the panel's freed heap pages back to the OS and swap the
        // pool back to the bar canvas (shared with the popout close,
        // F8 S1).
        self.schedule_pool_shrink_and_trim(self.popup_bar);
        // If the panel's host bar was disabled while the panel was open, it
        // was kept alive as the panel's canvas: now that the panel is closed,
        // honor the pending removal (never exiting — the watcher recreates
        // bars when the config re-enables them).
        let name = self.bars.get(self.popup_bar).and_then(|bar| bar.output_name.clone());
        if !output_enabled_in_config(&self.bar_config.document.outputs, name.as_deref()) {
            let idx = self.popup_bar;
            self.remove_bar(idx, false);
        }
        // Ending the panel also ends its auto-hide suppression: re-evaluate
        // every bar now, or a bar over a full-width window stays visible
        // until the next niri event happens to arrive.
        let count = self.bars.len();
        for idx in 0..count {
            self.refresh_auto_hidden(idx);
        }
    }

    /// Repaints the bar frame (the panel is part of it) after a panel edit.
    fn redraw_bar(&mut self) {
        self.mark_active_dirty();
        self.maybe_draw_active();
    }

    /// Panel geometry from the last bar frame, in bar-canvas coordinates.
    /// Panel geometry for the open panel (F17 T2): the desktop's own
    /// surface hosts the panel through the stored standalone layout;
    /// otherwise the last bar frame's bar-canvas panel.
    fn settings_layout(&self) -> Option<render::SettingsLayout> {
        if let Some(layout) = self.settings.desktop_layout.as_ref() {
            return Some(layout.clone());
        }
        self.active_layout()?.settings.clone()
    }

    /// Drag update: the visual value follows the pointer immediately and the
    /// file write is debounced.
    fn settings_move(&mut self, x: f32) {
        let Some(index) = self.settings.drag else {
            return;
        };
        let Some(layout) = self.settings_layout() else {
            return;
        };
        let Some(value) = layout.slider_value_at(index, x) else {
            return;
        };
        self.set_pending_slider(index, value as f64);
        self.settings_save_changed();
        self.redraw_settings_host();
    }

    /// Records a slider value locally: the panel shows it until the running
    /// config catches up through the watcher.
    fn set_pending_slider(&mut self, index: usize, value: f64) {
        let Some(control) = render::SliderControl::ALL.get(index).copied() else {
            return;
        };
        control.set(&mut self.settings.view, value as f32);
        self.settings.pending_sliders[index] = Some(value);
    }

    /// Left click inside the panel: flip a toggle (immediate write), pick a
    /// theme (immediate write) or start a slider drag.
    fn settings_press(&mut self, x: f32, y: f32) {
        let Some(layout) = self.settings_layout() else {
            return;
        };
        if layout.close_at(x, y) {
            self.close_settings_panel();
            return;
        }
        if let Some(name) = layout.output_toggle_at(x, y) {
            // Per-output bar toggle: flip the local entry for instant
            // feedback, then write `[output."NAME"] enabled` — the watcher
            // reconciles the bars live (create/remove).
            if let Some(entry) = self.settings.output_bars.iter_mut().find(|(n, _)| *n == name) {
                entry.1 = !entry.1;
                let value = entry.1;
                let name = entry.0.clone();
                self.redraw_settings_host();
                self.write_settings(|text| settings::set_output_enabled(text, &name, value));
            }
            return;
        }
        if let Some(index) = layout.toggle_at(x, y) {
            // The row carries its own control: the rendered order (the
            // F17 "Estilo" selector leads) is independent of ALL's.
            let Some(row) = layout.toggles.get(index) else {
                return;
            };
            let control = row.control;
            let all_index = render::ToggleControl::ALL
                .iter()
                .position(|all| *all == control)
                .expect("ALL member");
            let value = !control.value(&self.settings.view);
            control.set(&mut self.settings.view, value);
            self.settings.pending_toggles[all_index] = Some(value);
            self.redraw_settings_host();
            self.write_toggle(control, value);
            return;
        }
        if let Some(index) = layout.swatch_at(x, y) {
            self.select_theme(index);
            return;
        }
        if let Some(index) = layout.slider_at(x, y) {
            self.settings.drag = Some(index);
            if let Some(value) = layout.slider_value_at(index, x) {
                self.set_pending_slider(index, value as f64);
                self.settings_save_changed();
                self.redraw_settings_host();
            }
        }
    }

    /// Ends a slider drag; the quiet window restarts from the release so the
    /// whole gesture is one write burst.
    fn settings_release(&mut self) {
        if self.settings.drag.take().is_some() {
            self.settings_save_changed();
        }
    }

    /// Applies one theme preset to the config file.
    fn select_theme(&mut self, index: usize) {
        let Some(preset) = themes::PRESETS.get(index).copied() else {
            return;
        };
        self.settings.selected_theme = Some(index);
        self.settings.pending_theme = Some(index);
        // A manual choice is the newest theme intent: any matugen still
        // running for an older wallpaper pick is superseded.
        self.wallpaper_intent
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.redraw_settings_host();
        // Owned values: derived contrast trio entries are computed, not
        // preset literals (apply_theme takes any string-ish value).
        let pairs = themes::token_pairs(&preset);
        self.write_settings(|text| settings::apply_theme(text, &pairs));
    }

    /// Applies one toggle to the config file.
    fn write_toggle(&mut self, control: render::ToggleControl, value: bool) {
        // F17 T2: the style selector writes through the preset-aware
        // writer; the plain toggles keep the narrow set_bool surface.
        if control == render::ToggleControl::DesktopStyle {
            self.write_settings(|text| settings::set_desktop_enabled(text, value));
        } else {
            self.write_settings(|text| {
                settings::set_bool(text, control.table(), control.key(), value)
            });
        }
    }

    /// Reads the config file FRESH, applies `edit` and writes it back.
    ///
    /// The running `BarConfig` is never mutated here: a watched file is
    /// picked up by the F3 watcher, an unwatched one goes through the same
    /// reload pipeline directly. Comments and formatting survive because
    /// `edit` is a `toml_edit` round-trip.
    fn write_settings<F>(&mut self, edit: F)
    where
        F: FnOnce(&str) -> settings::Result<String>,
    {
        let Some(path) = self.settings_config_path() else {
            eprintln!("oh-shell settings: cannot resolve the config path");
            self.discard_settings_pending();
            return;
        };
        // One writer for the panel, the gallery and the wallpaper theme:
        // the candidate is fully evaluated BEFORE the file is replaced, the
        // replacement is a same-directory rename (permissions and symlink
        // targets preserved) and an external edit made meanwhile is never
        // overwritten.
        let outcome = settings::write_config_file(
            std::path::Path::new(&path),
            |text| edit(text).map_err(|err| err.to_string()),
            |candidate| {
                watch::try_reload(candidate, eval_bar_config)
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            },
            || true,
        );
        match outcome {
            Ok(true) => {
                // A watched file is picked up by the F3 watcher; an
                // unwatched one goes through the same reload pipeline now.
                if !self.config_watched {
                    self.reload_config();
                }
            }
            // Idempotent edit: no write, no spurious watcher reload.
            Ok(false) => {}
            Err(err) => {
                eprintln!("oh-shell settings: {err}");
                self.discard_settings_pending();
            }
        }
        self.refresh_settings_view();
        self.redraw_settings_host();
    }

    /// The config file the panel edits: OH_SHELL_CONFIG when known, else
    /// `~/.config/oh-shell/config.toml` (materialized on the first save).
    fn settings_config_path(&mut self) -> Option<String> {
        if let Some(path) = self.config_path.clone().or_else(|| self.source_path.clone()) {
            return Some(path);
        }
        let home = std::env::var_os("HOME")?;
        let path = std::path::Path::new(&home).join(".config/oh-shell/config.toml");
        let path = path.to_string_lossy().into_owned();
        self.source_path = Some(path.clone());
        self.config_path = Some(path.clone());
        Some(path)
    }

    /// Writes the debounced slider edits in one burst (one read, one write).
    fn flush_settings_write(&mut self) {
        let mut pending = Vec::new();
        for (index, value) in self.settings.pending_sliders.iter().enumerate() {
            if let Some(value) = value {
                if let Some(control) = render::SliderControl::ALL.get(index).copied() {
                    pending.push((control, *value));
                }
            }
        }
        if pending.is_empty() {
            return;
        }
        self.write_settings(|text| {
            let mut edited = text.to_string();
            for (control, value) in &pending {
                edited = settings::set_number(&edited, control.table(), control.key(), *value)?;
            }
            Ok(edited)
        });
    }

    /// Rebuilds the displayed values from the RUNNING config, keeping any
    /// local edit whose value the running config has not caught up with yet.
    fn refresh_settings_view(&mut self) {
        let running = settings::settings_from_document(&self.bar_config.document);
        let mut view = running;
        for (index, control) in render::SliderControl::ALL.iter().enumerate() {
            if let Some(pending) = self.settings.pending_sliders[index] {
                if (f64::from(control.value(&running)) - pending).abs() < 1e-6 {
                    self.settings.pending_sliders[index] = None;
                } else {
                    control.set(&mut view, pending as f32);
                }
            }
        }
        for (index, control) in render::ToggleControl::ALL.iter().enumerate() {
            if let Some(pending) = self.settings.pending_toggles[index] {
                if control.value(&running) == pending {
                    self.settings.pending_toggles[index] = None;
                } else {
                    control.set(&mut view, pending);
                }
            }
        }
        let current = self.matching_theme();
        match self.settings.pending_theme {
            Some(index) if Some(index) != current => self.settings.selected_theme = Some(index),
            _ => {
                self.settings.pending_theme = None;
                self.settings.selected_theme = current;
            }
        }
        self.settings.view = view;
        // Per-output bar toggles: every CONNECTED output (not just bars
        // alive — a disabled output must keep its toggle so the panel can
        // re-enable it), enabled from the running document (absent =
        // enabled).
        let mut names: Vec<String> = self
            .output_state
            .outputs()
            .filter_map(|output| self.output_state.info(&output).and_then(|info| info.name))
            .collect();
        names.sort();
        names.dedup();
        self.settings.output_bars = names
            .into_iter()
            .map(|name| {
                let enabled = self
                    .bar_config
                    .document
                    .outputs
                    .get(&name)
                    .map_or(true, |o| o.enabled);
                (name, enabled)
            })
            .collect();
    }

    /// Drops pending edits so the panel shows the running values again.
    fn discard_settings_pending(&mut self) {
        self.settings.pending_sliders = [None; render::SLIDER_COUNT];
        self.settings.pending_toggles = [None; render::TOGGLE_COUNT];
        self.settings.pending_theme = None;
    }

    /// Index of the preset whose palette matches the running `[tokens]`.
    ///
    /// The four core colors must be declared and equal. The F14 contrast
    /// trio follows: a preset-DECLARED token (Caelestia Ink's card/muted/
    /// on_accent) must exist in the config and match, while a DERIVED one
    /// stays optional — an absent token resolves to the same derived
    /// default, so the stock config (no trio lines) still matches Tokyo
    /// Night. A config that declares a DIFFERENT trio matches nothing:
    /// the panel then shows no selection, truthfully.
    fn matching_theme(&self) -> Option<usize> {
        let context = self.bar_config.document.eval_context().ok()?;
        let token = |name: &str| context.token(name).and_then(|value| value.as_color());
        themes::PRESETS.iter().position(|preset| {
            let required = |key: &str| match key {
                "card" => preset.card.is_some(),
                "muted" => preset.muted.is_some(),
                "on_accent" => preset.on_accent.is_some(),
                _ => true,
            };
            themes::token_pairs(preset).iter().all(|(key, value)| {
                match token(key) {
                    Some(current) => {
                        config::Color::parse_hex(value).is_ok_and(|color| color == current)
                    }
                    // Absent: fine only when the preset derives the value.
                    None => !required(key),
                }
            })
        })
    }

    /// Logical size of the output the bar lives on, for popup clamping.
    ///
    /// The height is unknown only before the output reports its mode; the menu
    /// then clamps horizontally and keeps the click's y.
    fn output_size(&self) -> (f32, f32) {
        let wanted = self
            .bars
            .get(self.active_bar)
            .and_then(|bar| bar.output_name.as_deref());
        for output in self.output_state.outputs() {
            let Some(info) = self.output_state.info(&output) else {
                continue;
            };
            if wanted.is_some() && info.name.as_deref() != wanted {
                continue;
            }
            if let Some((width, height)) = info.logical_size {
                return (width as f32, height as f32);
            }
        }
        (self.bars.first().map_or(1, |bar| bar.width) as f32, f32::INFINITY)
    }
}

impl CompositorHandler for Shell {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
        // Spike renders at scale 1; documented in the F0 findings.
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        let Some(idx) = self.bar_index_by_surface(_surface) else {
            // S27: a desktop strip's frame callback — release the strip's
            // commit gate and redraw what it still owes (the bars' own
            // rule: not dirty, the loop goes quiet).
            self.desktop_strip_frame(_surface);
            return;
        };
        self.bars[idx].frame_pending = false;
        if self.bars[idx].dirty {
            self.draw_bar_surface(idx);
        }
        // Bars marked dirty while this frame was in flight draw now; without
        // the sweep they would wait for the next event. draw() skips any bar
        // whose own frame callback is still pending.
        if self.bars.iter().any(|bar| bar.dirty) {
            self.draw();
        }
        // Not dirty: do not re-arm. The loop goes quiet until the next push.
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        let name = self.output_state.info(output).and_then(|info| info.name);
        let output = output.clone();
        // F15 T4: a compositor-chosen frame resolves its identity on the
        // first enter — same rule as the bars below. The enter also
        // reconciles the screen in the same breath: the output's true size
        // may already be known (update_output ran first — the inverse-order
        // reproduction), so the creation fallback cannot outlive the
        // association even if no later output event arrives. The adopt
        // marks the frame dirty; association and reload both redraw.
        if let Some(idx) = self
            .desktop_frames
            .iter()
            .position(|frame| frame.surface_edge(_surface).is_some())
        {
            let current = self.desktop_frames[idx].screen();
            let reported = self
                .output_state
                .info(&output)
                .and_then(|info| output_screen_size(&info));
            let plan = frame_event_plan(FrameEvent::Enter, false, current, reported);
            self.desktop_frames[idx].adopt_output(output.clone(), name.clone());
            if let Some(screen) = plan.reload {
                let layer_shell = self.layer_shell.as_ref();
                self.desktop_frames[idx].reload(
                    &self.bar_config,
                    screen,
                    self.scale,
                    layer_shell,
                    &self.shm,
                    &self.qh,
                );
            }
            self.draw_desktop();
        }
        if let Some(bar) = self
            .bars
            .iter_mut()
            .find(|bar| bar.layer.wl_surface().id() == _surface.id())
        {
            bar.output = Some(output);
            bar.output_name = name;
            bar.dirty = true; // its workspace set may differ from other outputs
        }
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl SeatHandler for Shell {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
        }
        // F16 T4 (S5): the launcher's keys — client-side repetition on
        // the shell's own loop (SCTK schedules the compositor's delay and
        // rate, and cancels on release and focus loss; repeats arrive in
        // the callback below). Zero idle wakeups: the repeat timers
        // exist only while a key is held. Registration is retried once
        // the loop exists (an early capability is remembered, never
        // dropped).
        if capability == Capability::Keyboard {
            self.ensure_keyboard(qh, &seat);
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.pointer.take().unwrap().release();
        }
        if capability == Capability::Keyboard {
            // No keyboard, no keys: drop the pending registration and stop
            // the launcher's repeat state with it (a held key must not
            // repeat through a dead seat).
            self.keyboard_pending = None;
            self.stop_launcher_repeat();
            // Focus memory dies with the seat: a later key must not route
            // through a keyboard that no longer exists.
            self.launcher_focus = None;
            if let Some(keyboard) = self.keyboard.take() {
                if keyboard.version() >= 3 {
                    keyboard.release();
                }
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

/// F16 T4 (S5): keyboard routing — the typed launcher is the only
/// keyboard surface the shell ever offers, so every key event resolves
/// against the frame the compositor gave the keyboard to
/// ([`Shell::launcher_focus`], tracked in `enter`/`leave`).
impl KeyboardHandler for Shell {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[smithay_client_toolkit::seat::keyboard::Keysym],
    ) {
        // Keys route only to the launcher's own surface (it holds the
        // keyboard while the drawer is open); any other focus means nothing
        // here. A held key from a previous focus never repeats across the
        // boundary. F18 T2 (S4): the Wi-Fi password entry's frame strip
        // is the other keyboard surface — while the entry is open and
        // this frame owns it, the keys route to the entry.
        let on_launcher_surface = self
            .launcher_surface
            .as_ref()
            .is_some_and(|launcher| launcher.owns_surface(surface));
        self.launcher_focus = (self.desktop_enabled() && on_launcher_surface)
            .then(|| surface.clone());
        self.launcher_held_key = None;
        // The Wi-Fi entry's focus: the surface must belong to the
        // owner whose entry is open (fail-closed like the launcher's).
        // F18 T5 (S6): the owner can also be a classic bar surface (the
        // status-panel path), not only a desktop frame.
        self.wifi_focus = match (&self.wifi_entry, self.desktop_enabled()) {
            (Some((WifiEntryHost::Frame(index), _)), true) => self
                .desktop_frames
                .get(*index)
                .filter(|frame| frame.owns_surface(surface))
                .map(|_| surface.clone()),
            (Some((WifiEntryHost::Bar(index), _)), _) => self
                .bars
                .get(*index)
                .filter(|bar| bar.layer.wl_surface().id() == surface.id())
                .map(|_| surface.clone()),
            _ => None,
        };
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        // Focus moved off the launcher surface: the held key stops
        // repeating and the focus memory retires. The outside-click
        // dismissal belongs to the surface's own press route, never to a
        // focus heuristic.
        self.launcher_held_key = None;
        self.launcher_focus = None;
        self.wifi_focus = None;
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        // F18 T2 (S4): the Wi-Fi password entry routes first — its
        // surface can never be the launcher's, so the two are disjoint.
        if self.wifi_focus.is_some() && self.wifi_entry.is_some() {
            let mods = desktop::wifi::WifiMods {
                ctrl: self.launcher_mods.ctrl,
                alt: self.launcher_mods.alt,
                shift: self.launcher_mods.shift,
            };
            if desktop::wifi::WifiEntry::repeatable(event.keysym, event.utf8.as_deref(), mods) {
                self.wifi_held_key = Some(event.clone());
            }
            self.wifi_key(event.keysym, event.utf8.as_deref(), mods);
            return;
        }
        self.launcher_held_key = Some(event.clone());
        self.desktop_launcher_key(event.keysym, event.utf8.as_deref(), self.launcher_mods);
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        // The compositor synthesizes this repeat itself (KWin ≥ 6.8 does
        // for wl_keyboard ≥ 7 clients); apply it through the shared
        // policy. The Wi-Fi entry repeats text and BackSpace only.
        if self.wifi_focus.is_some() && self.wifi_entry.is_some() {
            let held = self
                .wifi_held_key
                .as_ref()
                .is_some_and(|held| held.raw_code == event.raw_code);
            if held {
                let mods = desktop::wifi::WifiMods {
                    ctrl: self.launcher_mods.ctrl,
                    alt: self.launcher_mods.alt,
                    shift: self.launcher_mods.shift,
                };
                self.wifi_key(event.keysym, event.utf8.as_deref(), mods);
            }
            return;
        }
        self.launcher_repeat_key(&event);
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        if self
            .launcher_held_key
            .as_ref()
            .is_some_and(|held| held.raw_code == event.raw_code)
        {
            self.launcher_held_key = None;
        }
        if self
            .wifi_held_key
            .as_ref()
            .is_some_and(|held| held.raw_code == event.raw_code)
        {
            self.wifi_held_key = None;
        }
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        modifiers: smithay_client_toolkit::seat::keyboard::Modifiers,
        _raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _layout: u32,
    ) {
        self.launcher_mods = desktop::launcher::LauncherMods {
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
        };
    }
}

impl PointerHandler for Shell {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let on_banner = self
                .banner_layer
                .as_ref()
                .is_some_and(|banner| banner.wl_surface().id() == event.surface.id());
            if on_banner {
                if let PointerEventKind::Press { button, .. } = event.kind {
                    if button == BTN_LEFT {
                        self.dismiss_banner();
                    }
                }
                continue;
            }
            let on_menu = self
                .menu_layer
                .as_ref()
                .is_some_and(|menu| menu.wl_surface().id() == event.surface.id());
            if on_menu {
                match event.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.menu_move(event.position.0 as f32, event.position.1 as f32);
                    }
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        self.menu_press(event.position.0 as f32, event.position.1 as f32);
                    }
                    PointerEventKind::Leave { .. } => {
                        if self.menu_hover.take().is_some() {
                            self.draw_menu();
                        }
                    }
                    _ => {}
                }
                continue;
            }
            // F17 T2: the desktop-hosted settings panel owns every event
            // on its sheet — the same handlers the bar path uses (the
            // stored standalone layout routes them), then it is consumed
            // outside the desktop routing below.
            let on_settings_surface = self
                .settings_layer
                .as_ref()
                .is_some_and(|layer| layer.wl_surface().id() == event.surface.id());
            if on_settings_surface {
                // The closed sheet stays parked at 1x1 (the menu's rule):
                // a stray event on it is consumed, never routed into the
                // bar or desktop paths underneath.
                if !self.settings.open {
                    continue;
                }
                let position = (event.position.0 as f32, event.position.1 as f32);
                match event.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.handle_move(position.0, position.1);
                    }
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        self.pointer_pos = position;
                        self.handle_press();
                    }
                    PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                        self.handle_release();
                    }
                    PointerEventKind::Leave { .. } => {
                        // A drag that leaves the sheet finalizes like a
                        // release (the bar paths' rule); the hover ring
                        // clears with a repaint.
                        if self.settings.drag.take().is_some() {
                            self.settings_save_changed();
                        }
                        if self.settings.hover_swatch.take().is_some() {
                            self.draw_desktop_settings();
                        }
                    }
                    _ => {}
                }
                continue;
            }
            // F15 T4: the framed desktop routes its own hits. Its strips
            // are not bars — under an enabled profile every remaining
            // surface here belongs to a frame, and the bar path below is
            // unreachable (a disabled profile never enters this branch,
            // so the horizontal paths are untouched). T5: enter/motion
            // and leave drive the drawers (hot edges, containment,
            // leave grace); presses keep the rail's real actions and
            // open the drawer-bound targets.
            if self.desktop_enabled() {
                // F16 T4 (S5, L16): the launcher's own surface owns every
                // event on it. A press routes rows, keeps the page inside,
                // or closes and is consumed outside an engaged launcher;
                // motion drives the drawer hover and the row selection.
                let on_launcher_surface = self
                    .launcher_surface
                    .as_ref()
                    .is_some_and(|surface| surface.owns_surface(&event.surface));
                if on_launcher_surface {
                    match event.kind {
                        PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                            self.desktop_launcher_pointer_press(event.position);
                        }
                        PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                            self.desktop_pointer = Some((event.surface.clone(), event.position));
                            self.desktop_launcher_motion(event.position);
                        }
                        PointerEventKind::Leave { .. } => {
                            if self
                                .desktop_pointer
                                .as_ref()
                                .is_some_and(|(pointed, _)| pointed.id() == event.surface.id())
                            {
                                self.desktop_pointer = None;
                            }
                            self.desktop_launcher_leave();
                        }
                        PointerEventKind::Axis { vertical, .. } => {
                            self.desktop_launcher_axis(vertical);
                        }
                        _ => {}
                    }
                    continue;
                }
                match event.kind {
                    PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                        // F16 S7: the OSD panel's sliders route first — its
                        // page lives on the right strip and, when shown, it
                        // owns the press (the session page never shows
                        // beside it).
                        if let Some((index, kind, fraction)) =
                            self.desktop_osd_hit(&event.surface, event.position)
                        {
                            self.desktop_osd_press(index, kind, fraction);
                        } else if let Some((index, slot)) =
                            self.desktop_popout_hit(&event.surface, event.position)
                        {
                            // F16 T3: the popout page routes before the
                            // rail (its box lives beside the rail on the
                            // left strip; the rail route stays untouched).
                            self.desktop_popout_press(index, slot);
                        } else if let Some((index, output_name, target)) =
                            self.desktop_hit(&event.surface, event.position)
                        {
                            self.desktop_press(index, output_name, target);
                        } else if let Some((index, slot)) =
                            self.desktop_dashboard_hit(&event.surface, event.position)
                        {
                            // F15 T6: the top strip routes the drawn
                            // dashboard page (tabs, transport, slider);
                            // the rail route above stays untouched.
                            self.desktop_dashboard_press(index, slot);
                        } else if let Some((index, id)) =
                            self.desktop_toast_hit(&event.surface, event.position)
                        {
                            // F17 T14: the toast stack routes before the
                            // panel — the corner's owner at this instant
                            // (the page below publishes nothing then).
                            self.desktop_toast_press(index, id);
                        } else if let Some((index, slot)) =
                            self.desktop_panel_hit(&event.surface, event.position)
                        {
                            // F15 T7: the strips route the drawn panels —
                            // mute icons, level sliders, the DND switch,
                            // Clear all, note dismisses, session actions
                            // — through the shell's existing command
                            // paths; the rail and dashboard routes above
                            // stay untouched.
                            self.desktop_panel_press(index, slot);
                        }
                    }
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        // F16 S7: the wheel aims with the last pointer
                        // position, so motion remembers it.
                        self.desktop_pointer =
                            Some((event.surface.clone(), event.position));
                        // An in-flight panel or popout drag steers its
                        // slider and freezes the drawer/popout routing:
                        // the surface stays open while the pointer strays
                        // outside it.
                        if !self.desktop_osd_drag_motion(&event.surface, event.position)
                            && !self.desktop_popout_drag_motion(&event.surface, event.position)
                            && !self.desktop_dash_drag_motion(&event.surface, event.position)
                        {
                            self.desktop_drawer_motion(&event.surface, event.position);
                        }
                    }
                    PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                        // F16 S7/T3: the panel and popout drags' releases
                        // commit the final value wherever the pointer is
                        // (the F13 settle rules own the commit).
                        self.desktop_osd_drag_release();
                        self.desktop_popout_drag_release();
                        self.desktop_dash_drag_release();
                    }
                    PointerEventKind::Leave { .. } => {
                        // F16 S7/T3: a drag that leaves mid-gesture
                        // finalizes like a release (the bar paths' rule) —
                        // then the leave routes the drawer memory as usual.
                        self.desktop_osd_drag_release();
                        self.desktop_popout_drag_release();
                        self.desktop_dash_drag_release();
                        if self
                            .desktop_pointer
                            .as_ref()
                            .is_some_and(|(pointed, _)| pointed.id() == event.surface.id())
                        {
                            self.desktop_pointer = None;
                        }
                        self.desktop_drawer_leave(&event.surface);
                    }
                    PointerEventKind::Axis { vertical, .. } => {
                        // F16 S7/T3: wheel over a panel column or the
                        // popout's slider steps it through the existing
                        // write paths; F16 T5: the launcher's wheel walks
                        // its list.
                        self.desktop_osd_axis(&event.surface, vertical);
                        self.desktop_popout_axis(&event.surface, vertical);
                    }
                    _ => {}
                }
                continue;
            }
            let Some(bar_idx) = self.bar_index_by_surface(&event.surface) else {
                continue;
            };
            self.active_bar = bar_idx;
            // Live pointer on the bar: keep its reveal alive while it lasts.
            if let Some(bar) = self.bars.get_mut(bar_idx) {
                if bar.revealed {
                    bar.revealed_at = Some(Instant::now());
                }
            }
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    if self.bars.get(self.active_bar).is_some_and(|bar| bar.auto_hidden) {
                        self.reveal_bar(self.active_bar);
                    }
                    self.handle_move(event.position.0 as f32, event.position.1 as f32);
                }
                PointerEventKind::Motion { .. } => {
                    self.handle_move(event.position.0 as f32, event.position.1 as f32);
                }
                PointerEventKind::Press { button, .. } => match button {
                    BTN_LEFT => self.handle_press(),
                    BTN_RIGHT => self.handle_right_press(),
                    _ => {}
                },
                PointerEventKind::Release { button, .. } => {
                    if button == BTN_LEFT {
                        self.handle_release();
                    }
                }
                PointerEventKind::Leave { .. } => {
                    // A drag that leaves the surface never sees its release:
                    // end it here so the debounced write still commits.
                    if self.settings.drag.is_some() {
                        self.settings_release();
                    }
                    // T2 S3 (supersedes the F10 cancel advisory): a volume
                    // drag that leaves the surface finalizes exactly like a
                    // release — the live writes already moved the real
                    // volume, so the latest preview commits once and the
                    // latch cannot leak into stale later events.
                    self.finish_audio_drag();
                    // T1 S2: a brightness drag that leaves the surface
                    // finalizes exactly as on release — the value was applied
                    // live, so the final commit lands once and the latch
                    // cannot leak into stale later motion.
                    self.finish_brightness_drag();
                    if self.hover_hora || self.hover_button.is_some() {
                        self.hover_hora = false;
                        self.hover_button = None;
                        self.mark_active_dirty();
                        self.maybe_draw_active();
                    }
                    // Left the revealed bar: re-evaluate the hide rule.
                    if self
                        .bars
                        .get(self.active_bar)
                        .is_some_and(|bar| bar.revealed)
                    {
                        if let Some(bar) = self.bars.get_mut(self.active_bar) {
                            bar.revealed = false;
                        }
                        self.refresh_auto_hidden(self.active_bar);
                    }
                }
                _ => {}
            }
        }
    }
}

impl OutputHandler for Shell {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        // Hotplug: a monitor connected at runtime gets its own bar (F5 T5).
        // During the startup roundtrip the stored states are still None;
        // the startup loop owns bar creation then.
        let Some(compositor) = self.compositor.as_ref() else {
            return;
        };
        let Some(layer_shell) = self.layer_shell.as_ref() else {
            return;
        };
        let name = self.output_state.info(&output).and_then(|i| i.name);
        let outputs_map = self.bar_config.document.outputs.clone();
        if !output_wanted(name.as_deref()) || !output_enabled_in_config(&outputs_map, name.as_deref())
        {
            return;
        }
        // F15 T4: hotplug under the framed desktop gets a strip set, not a
        // horizontal bar (F5 T5's bar hotplug is the disabled-profile path).
        if self.desktop_enabled() {
            let _ = create_desktop_frame(
                &mut self.desktop_frames,
                &self.output_state,
                &self.shm,
                self.scale,
                &self.bar_config,
                qh,
                compositor,
                layer_shell,
                Some(&output),
            );
            return;
        }
        let _ = create_bar(
            &mut self.bars,
            &self.shm,
            self.bar_height,
            self.scale,
            &self.output_state,
            qh,
            compositor,
            layer_shell,
            Some(&output),
        );
    }
    fn update_output(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        // F15 T4: a frame created before the output reported its mode kept
        // the 1920×1080 fallback (configure adoption is disabled without a
        // known bound); reconcile it now that wl_output speaks. Fires on
        // every output event batch: unchanged reports must not churn (the
        // differs-only guard), and the reload's own configure echoes are a
        // fixpoint (clamped adoption), so this cannot loop. No creation
        // here — the OH_SHELL_OUTPUT pin stays with the creation paths.
        if self.desktop_frames.is_empty() {
            return;
        }
        let reported = self
            .output_state
            .info(&output)
            .and_then(|info| output_screen_size(&info));
        if let Some(idx) = self
            .desktop_frames
            .iter()
            .position(|frame| frame.output_matches(&output))
        {
            // output_matches ⇒ the frame is associated with this output.
            let current = self.desktop_frames[idx].screen();
            let plan = frame_event_plan(FrameEvent::OutputUpdate, true, current, reported);
            if let Some(screen) = plan.reload {
                let layer_shell = self.layer_shell.as_ref();
                self.desktop_frames[idx].reload(
                    &self.bar_config,
                    screen,
                    self.scale,
                    layer_shell,
                    &self.shm,
                    &self.qh,
                );
                self.draw_desktop();
                // The launcher page is laid out from its surface's
                // configured size, but its drawer spans are measured off
                // this frame: a late output update must repaint it, in
                // whichever order the configure and the report arrived.
                if self.launcher_owner == Some(idx) {
                    if let Some(frame) = self.desktop_frames.get_mut(idx) {
                        frame.mark_launcher_dirty();
                    }
                    self.sync_launcher_input();
                    self.draw_launcher_surface();
                }
            }
        }
    }
    fn output_destroyed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        // The compositor closes the layer surface on the dying output and
        // closed() removes the bar; this is housekeeping if that has not
        // happened yet.
        if let Some(idx) = self
            .bars
            .iter()
            .position(|bar| bar.output.as_ref() == Some(&output))
        {
            self.remove_bar(idx, true);
        }
        // F15 T4: the same housekeeping for the desktop strips.
        if let Some(pos) = self
            .desktop_frames
            .iter()
            .position(|frame| frame.output_matches(&output))
        {
            self.remove_desktop_frame(pos);
            if self.desktop_frames.is_empty() && self.desktop_enabled() {
                self.exit_requested = true;
            } else {
                self.apply_desktop_drawers();
            }
        }
    }
}

impl LayerShellHandler for Shell {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.menu_layer.as_ref() == Some(layer) {
            self.menu_layer = None;
            self.menu_requested = false;
            self.menu = None;
            self.menu_hover = None;
            self.menu_pool = None;
            self.menu_pool_size = 0;
            self.menu_configured = None;
            return;
        }
        // F17 T2: the settings sheet died (compositor close). Drop it and
        // reset the panel state with the same teardown as a close — never
        // a phantom open panel.
        if self.settings_layer.as_ref() == Some(layer) {
            self.settings_layer = None;
            self.settings_pool = None;
            self.settings_pool_size = 0;
            self.settings_configured = None;
            self.settings_parked = false;
            self.settings.desktop_layout = None;
            self.settings_frame_index = None;
            self.settings.open = false;
            self.settings.drag = None;
            self.settings.hover_swatch = None;
            return;
        }
        if self.banner_layer.as_ref() == Some(layer) {
            self.banner_layer = None;
            self.banner = None;
            self.banner_configure = BannerConfigure::default();
            return;
        }
        // F13: the OSD's surface died (output removal); shows no-op until a
        // reload path recreates it. The OSD state machine keeps running.
        if let Some(overlay) = &mut self.osd_overlay {
            if overlay.owns(layer) {
                overlay.closed();
                return;
            }
        }
        // F16 T4: the launcher's own surface died (output removal or a
        // compositor close). Drop it, close the drawer it belonged to and
        // settle: no half-open launcher survives its surface.
        if self
            .launcher_surface
            .as_ref()
            .is_some_and(|surface| surface.owns(layer))
        {
            self.destroy_launcher_surface();
            if let Some(index) = self.launcher_owner {
                let now = self.desktop_now();
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    frame
                        .drawers_mut()
                        .close_direct(desktop::drawer::Drawer::Launcher, now);
                }
            }
            self.apply_desktop_drawers();
            return;
        }
        // F15 T4: the desktop strip's output died. Removing the last frame
        // leaves nothing to render — exit, like the last bar's death.
        if let Some(pos) = self.desktop_frames.iter().position(|frame| frame.owns(layer)) {
            self.remove_desktop_frame(pos);
            if self.desktop_frames.is_empty() && self.desktop_enabled() {
                self.exit_requested = true;
            } else {
                self.apply_desktop_drawers();
            }
            return;
        }
        if let Some(idx) = self.bar_index_by_layer(layer) {
            self.remove_bar(idx, true);
            return;
        }
        self.exit_requested = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if self.menu_layer.as_ref() == Some(layer) {
            let width = NonZeroU32::new(configure.new_size.0).map_or(1, NonZeroU32::get);
            let height = NonZeroU32::new(configure.new_size.1).map_or(1, NonZeroU32::get);
            self.menu_configured = Some((width, height));
            // Follow the compositor if it sized the surface differently from
            // the request: the buffer must match the surface.
            if let Some(layout) = &mut self.menu {
                layout.size = (width as f32, height as f32);
            }
            self.draw_menu();
            return;
        }
        // F17 T2: the settings sheet's configure is its draw license (the
        // open path commits a new size and waits for this).
        if self.settings_layer.as_ref() == Some(layer) {
            let width = NonZeroU32::new(configure.new_size.0).map_or(1, NonZeroU32::get);
            let height = NonZeroU32::new(configure.new_size.1).map_or(1, NonZeroU32::get);
            self.settings_configured = Some((width, height));
            self.draw_desktop_settings();
            return;
        }
        if self.banner_layer.as_ref() == Some(layer) {
            let fallback = self.banner.as_ref().map(|banner| banner.size).unwrap_or((1, 1));
            let width = NonZeroU32::new(configure.new_size.0)
                .map_or(fallback.0, NonZeroU32::get);
            let height = NonZeroU32::new(configure.new_size.1)
                .map_or(fallback.1, NonZeroU32::get);
            match self.banner_configure.configure((width, height)) {
                BannerConfigureAction::Draw => {
                    if let Some(banner) = &mut self.banner {
                        banner.size = (width, height);
                    }
                    self.draw_banner();
                }
                BannerConfigureAction::Reconfigure | BannerConfigureAction::Ignore => {}
            }
            return;
        }
        // F13: the OSD paints through its own configure lifecycle.
        if let Some(overlay) = &mut self.osd_overlay {
            if overlay.owns(layer) {
                overlay.configure(configure.new_size);
                return;
            }
        }
        // F16 T4: the launcher surface's configure is the moment it may
        // attach its first buffer (the bufferless initial commit asked for
        // it); the input region applies with that same commit. A configure
        // is a repaint request for the OWNER FRAME's one dirty flag (the
        // surface has no second flag), and a size change retires the old
        // page first: input and keyboard stay released until a page is
        // painted at the new size.
        if self
            .launcher_surface
            .as_ref()
            .is_some_and(|surface| surface.owns(layer))
        {
            let changed = self
                .launcher_surface
                .as_mut()
                .is_some_and(|surface| surface.configure(configure.new_size));
            if let Some(index) = self.launcher_owner {
                if let Some(frame) = self.desktop_frames.get_mut(index) {
                    if changed {
                        frame.retire_launcher_page();
                    }
                    frame.mark_launcher_dirty();
                }
            }
            self.sync_launcher_input();
            self.draw_launcher_surface();
            return;
        }
        // F15 T4: the desktop strips paint through their own lifecycle; a
        // revealing configure folds the true screen extents back in,
        // clamped to the real output size so a stale echo can never
        // ratchet the geometry (F15 reproduction: width=17954 on 1280×800).
        if !self.desktop_frames.is_empty() {
            let mut ours = false;
            for idx in 0..self.desktop_frames.len() {
                if !self.desktop_frames[idx].owns(layer) {
                    continue;
                }
                let output = self.desktop_frames[idx].output().cloned();
                let max_screen = self.desktop_max_screen(output.as_ref());
                self.desktop_frames[idx].configure(
                    layer,
                    configure.new_size,
                    &self.bar_config,
                    max_screen,
                    self.layer_shell.as_ref(),
                    &self.shm,
                    &self.qh,
                );
                ours = true;
            }
            if ours {
                self.draw_desktop();
                // A strip configure may have re-planned the drawer spans:
                // the launcher surface's region and page follow them.
                self.sync_launcher_input();
                self.draw_launcher_surface();
                return;
            }
        }
        let Some(idx) = self.bar_index_by_layer(layer) else {
            return;
        };
        let mut needs_draw = false;
        if let Some(bar) = self.bars.get_mut(idx) {
            bar.width = NonZeroU32::new(configure.new_size.0).map_or(bar.width, NonZeroU32::get);
            bar.height = NonZeroU32::new(configure.new_size.1).map_or(bar.height, NonZeroU32::get);
            bar.dirty = true;
            needs_draw = !bar.frame_pending;
        }
        if needs_draw {
            self.draw_bar_surface(idx);
        }
    }
}

impl ShmHandler for Shell {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(Shell);

impl ProvidesRegistryState for Shell {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_dispatch2!(Shell);

/// `[module.tray] menu = false` disables the right-click popup; default on.
fn tray_menu_enabled(document: &config::Document) -> bool {
    document
        .modules
        .get("tray")
        .and_then(|m| m.params.get("menu"))
        .and_then(|expr| match expr {
            config::Expr::Lit(config::Lit::Bool(b)) => Some(*b),
            _ => None,
        })
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    // F15 T4: the reload reconciliation respects the OH_SHELL_OUTPUT pin.

    // The rail routes its hits through the same decision helpers the bar
    // uses — resolved at PRESS time, never from a stale snapshot.

    // -- F15 T5: drawer routing bindings + pace cadence ------------------

    #[test]
    fn rail_drawer_targets_bind_the_reference_drawers() {
        use desktop::drawer::Drawer;
        assert_eq!(
            rail_drawer_target(&render::rail::RailTarget::Clock),
            Some(Drawer::Dashboard),
            "the clock opens the dashboard (the reference binding)"
        );
        assert_eq!(
            rail_drawer_target(&render::rail::RailTarget::Dashboard),
            Some(Drawer::Dashboard)
        );
        assert_eq!(
            rail_drawer_target(&render::rail::RailTarget::Session),
            Some(Drawer::Session)
        );
        assert_eq!(
            rail_drawer_target(&render::rail::RailTarget::Notifications),
            Some(Drawer::Notifications)
        );
        // F15 T7: the status pill opens its control center — the
        // reservation is complete.
        assert_eq!(
            rail_drawer_target(&render::rail::RailTarget::Status),
            Some(Drawer::Controls),
            "the status pill opens the controls drawer"
        );
        // Still reserved until its desktop surface lands: the layout
        // chip (no compositor state yet) and the active-window column
        // (T3 opens its hover popout from that target instead). The F17
        // settings gear opens the panel surface, not a drawer.
        assert_eq!(rail_drawer_target(&render::rail::RailTarget::Layout), None);
        assert_eq!(rail_drawer_target(&render::rail::RailTarget::Settings), None);
        assert_eq!(rail_drawer_target(&render::rail::RailTarget::ActiveWindow), None);
        assert_eq!(
            rail_drawer_target(&render::rail::RailTarget::Workspace { index: 0 }),
            None
        );
        // F16 T3 (S1): the logo toggles the bottom launcher drawer on
        // click — the reference taskbarLogo's own action.
        assert_eq!(
            rail_drawer_target(&render::rail::RailTarget::Launcher),
            Some(Drawer::Launcher),
            "the logo toggles the launcher"
        );
    }

    #[test]
    fn rail_popout_focus_follows_the_reference_hover_rules() {
        use desktop::popout::Popout;
        // Speaker and mic open the audio popout, each its own device.
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Audio { device: audio::Device::Output }, "", false, true),
            Some(Popout::Audio { device: audio::Device::Output })
        );
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Audio { device: audio::Device::Mic }, "", false, true),
            Some(Popout::Audio { device: audio::Device::Mic })
        );
        // The active window opens its popout — but a rail showing
        // "Desktop" opens nothing (the reference's rule).
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::ActiveWindow, "kitty", false, true),
            Some(Popout::ActiveWindow)
        );
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::ActiveWindow, "", false, true),
            None,
            "\"Desktop\" shows no popout"
        );
        // A tray item with a menu opens its menu; without one it opens
        // the item's hover tip (S6: «cuando paso el mouse sobre el
        // icono para actualizar no aparece el hover» — the menu-less
        // Cachy-Update icon answered nothing while its siblings did).
        // With the popup surface disabled both stay closed.
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Tray { key: "nm".into() }, "", true, true),
            Some(Popout::TrayMenu { key: "nm".into() })
        );
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Tray { key: "nm".into() }, "", false, true),
            Some(Popout::TrayTip { key: "nm".into() }),
            "a menu-less tray item shows its title tip"
        );
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Tray { key: "nm".into() }, "", true, false),
            None,
            "the popup surface knob keeps gating menus"
        );
        // Click-only targets: the logo, the power button, the clock, the
        // workspaces, the layout chip, the bell, the status pill and the
        // F17 settings gear open no popout on hover.
        for target in [
            render::rail::RailTarget::Launcher,
            render::rail::RailTarget::Session,
            render::rail::RailTarget::Clock,
            render::rail::RailTarget::Dashboard,
            render::rail::RailTarget::Layout,
            render::rail::RailTarget::Status,
            render::rail::RailTarget::Notifications,
            render::rail::RailTarget::Settings,
            render::rail::RailTarget::Workspace { index: 0 },
        ] {
            assert_eq!(
                rail_popout_focus(&target, "kitty", true, true),
                None,
                "{target:?} is a click-only target"
            );
        }
    }

    #[test]
    fn the_updaters_second_hover_answers_with_the_tip_after_an_empty_menu() {
        use desktop::popout::Popout;
        fn ms(value: u64) -> Duration {
            Duration::from_millis(value)
        }
        // F17 T11 S14, the LIVE item's shape (introspected read-only over
        // the session bus): ItemIsMenu=false yet Menu="/MenuBar" exported,
        // and a DBusMenu whose root carries `children-display: submenu`
        // with ZERO children — AboutToShow answers false and the layout
        // never fills. The old chain routed the menu on the bare property,
        // suppressed the box, refused the empty layout… and then the
        // router kept re-asserting the dead not-ready TrayMenu: the popout
        // showed once (the tip, before a refresh picked the Menu up) and
        // never again. This walks hover #1 and hover #2 over the pure chain.
        let key = "org.kde.StatusNotifierItem-2020-1";
        let identity = (":1.35", "/MenuBar");
        let motion =
            crate::desktop::MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 };

        // -- Hover #1: the SNI Menu property routes the menu.
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Tray { key: key.into() }, "", true, true),
            Some(Popout::TrayMenu { key: key.into() })
        );
        // The router opens it; the wiring suppresses the box while the
        // fetch runs.
        let mut popout = desktop::popout::PopoutState::new(motion);
        popout.focus(Popout::TrayMenu { key: key.into() }, 540.0, ms(0));
        popout.set_ready(false, ms(0));
        assert!(!popout.ready() && popout.wants_content(), "suppressed while fetching");
        // The fetch answers EMPTY (the real shape): refused — never an
        // empty box.
        assert_eq!(
            desktop::window::tray_menu_adoption(true, None, identity, true),
            desktop::window::TrayMenuAdoption::Empty
        );
        // THE FIX: the empty answer is remembered as the item's known-empty
        // menu identity and the open popout converts to the title tip at
        // once, so hover #1 still answers.
        popout.note_tray_menu_empty(identity.0, identity.1);
        popout.focus(Popout::TrayTip { key: key.into() }, 540.0, ms(2));
        popout.set_ready(true, ms(2));
        assert!(popout.ready(), "hover #1 answers: the tip is renderable");

        // -- Hover #2 (leave and return): the decision folds the
        // known-empty identity — the bare Menu property no longer routes
        // the menu.
        assert!(tray_hover_has_menu(Some(identity), None), "an unknown identity still routes the menu");
        assert!(
            !tray_hover_has_menu(None, None),
            "menu-less stays tip"
        );
        assert!(
            tray_hover_has_menu(Some((":1.35", "/MenuBar")), Some((":1.35", "/Other"))),
            "a different path is a different menu"
        );
        assert!(
            !tray_hover_has_menu(Some(identity), Some(identity)),
            "the known-empty identity routes the tip instead"
        );
        let second = rail_popout_focus(
            &render::rail::RailTarget::Tray { key: key.into() },
            "",
            tray_hover_has_menu(Some(identity), Some(identity)),
            true,
        );
        assert_eq!(second, Some(Popout::TrayTip { key: key.into() }));
        // …and the router re-asserts the LIVING tip instead of re-opening
        // a suppressed fetch: one Keep, the content stays renderable.
        let events = desktop::popout::popout_pointer_events(
            &popout,
            None,
            Some(desktop::popout::PopoutPointerHit::Rail(second.unwrap())),
        );
        assert_eq!(
            events,
            vec![desktop::popout::PopoutPointerEvent::Keep],
            "the second hover keeps a living tip"
        );
        assert!(popout.ready(), "the second hover never suppresses the tip");
    }

    #[test]
    fn a_tray_popout_identity_follows_membership_and_menu() {
        // S10: the popout is bound to the item's stable key + menu
        // identity, never an index: after another app closes the updater
        // still resolves its own menu.
        let item = |key: &str, menu: Option<&str>| tray::TrayItem {
            key: key.into(),
            service: ":1.42".into(),
            owner: ":1.42".into(),
            path: "/StatusNotifierItem".into(),
            id: key.into(),
            title: String::new(),
            status: tray::TrayStatus::Active,
            icon_pixmap: Vec::new(),
            icon_name: String::new(),
            menu: menu.map(str::to_string),
        };
        let mut items = vec![item("updater", Some("/MenuBar"))];
        assert_eq!(
            tray_menu_identity(&items, "updater"),
            Some((":1.42".into(), "/MenuBar".into()))
        );
        items.push(item("artcraft", Some("/Menu")));
        assert_eq!(tray_menu_identity(&items, "artcraft").unwrap().1, "/Menu");
        items.retain(|item| item.key != "artcraft");
        assert_eq!(
            tray_menu_identity(&items, "artcraft"),
            None,
            "a closed app has no popout"
        );
        assert_eq!(
            tray_menu_identity(&items, "updater").unwrap().1,
            "/MenuBar",
            "the remaining item keeps its own menu after the removal"
        );
        items[0].menu = None;
        assert_eq!(tray_menu_identity(&items, "updater"), None, "no menu, no popout");
    }

    #[test]
    fn popout_press_decision_routes_only_existing_paths() {
        use desktop::window::PopoutSlot;
        use render::popout::Slot;
        // A device row switches the default through the audio backend.
        assert_eq!(
            popout_press_decision(
                Some(PopoutSlot::Row(Slot::Device {
                    device: audio::Device::Output,
                    name: "sink.b".into()
                })),
                None,
            ),
            PopoutPress::Device { device: audio::Device::Output, name: "sink.b".into() }
        );
        // A menu leaf clicks; a parent row expands in place.
        let tree = menu::MenuTree {
            id: 0,
            children: vec![
                menu::MenuTree {
                    id: 1,
                    label: "Open".into(),
                    enabled: true,
                    submenu: false,
                    children: Vec::new(),
                },
                menu::MenuTree {
                    id: 2,
                    label: "Outputs".into(),
                    enabled: true,
                    submenu: true,
                    children: Vec::new(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            popout_press_decision(Some(PopoutSlot::Row(Slot::Menu { id: 1 })), Some(&tree)),
            PopoutPress::MenuClick { id: 1 }
        );
        assert_eq!(
            popout_press_decision(Some(PopoutSlot::Row(Slot::Menu { id: 2 })), Some(&tree)),
            PopoutPress::MenuSubmenu { id: 2 }
        );
        // A row the stored tree does not list stays inert (fail-closed).
        assert_eq!(
            popout_press_decision(Some(PopoutSlot::Row(Slot::Menu { id: 99 })), Some(&tree)),
            PopoutPress::Inert
        );
        // The Back row pops; a slider press carries its groove fraction.
        assert_eq!(
            popout_press_decision(Some(PopoutSlot::Row(Slot::Back)), None),
            PopoutPress::MenuBack
        );
        assert_eq!(
            popout_press_decision(Some(PopoutSlot::Volume(0.4)), None),
            PopoutPress::Volume { fraction: 0.4 }
        );
        assert_eq!(popout_press_decision(None, None), PopoutPress::Inert);
    }

    #[test]
    fn the_power_slots_open_the_power_panel() {
        // F18 T1 (S2/S3): the battery and power-profile slots answer a
        // hover with the shared power panel (the audio slots' rule);
        // the pill's own reservation stays the controls drawer.
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Battery, "", false, true),
            Some(desktop::popout::Popout::Power)
        );
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::PowerProfile, "", false, true),
            Some(desktop::popout::Popout::Power)
        );
        assert_eq!(
            rail_popout_focus(&render::rail::RailTarget::Status, "", false, true),
            None,
            "the pill itself keeps its click-only controls reservation"
        );
    }

    #[test]
    fn popout_press_decision_routes_profile_rows() {
        use desktop::window::PopoutSlot;
        use render::popout::Slot;
        // A profile row routes to the profile switch, which the state
        // gate validates at the shell (the daemon's own list).
        assert_eq!(
            popout_press_decision(
                Some(PopoutSlot::Row(Slot::Profile { name: "performance".into() })),
                None,
            ),
            PopoutPress::Profile { name: "performance".into() }
        );
    }

    #[test]
    fn power_profile_switch_gates_the_daemons_own_list() {
        // F18 T1 (S3): the switch goes through EXISTING state only — no
        // service, no switch; a name the daemon does not offer, no
        // switch (fail-closed); the active profile is a no-op.
        let state = Some(power::ProfilesState {
            available: vec!["power-saver".into(), "balanced".into(), "performance".into()],
            active: "balanced".into(),
        });
        assert_eq!(
            power_profile_switch(&state, "performance"),
            Some(power::PowerCommand::SetProfile("performance".into()))
        );
        assert_eq!(
            power_profile_switch(&state, "balanced"),
            None,
            "switching to the active profile is a no-op"
        );
        assert_eq!(
            power_profile_switch(&state, "turbo"),
            None,
            "a name the daemon does not offer never reaches the bus"
        );
        assert_eq!(
            power_profile_switch(&None, "balanced"),
            None,
            "no service → no switch"
        );
    }

    #[test]
    fn wifi_row_decision_reads_the_rows_own_state() {
        // F18 T2 (S4): connected → disconnect; saved → activate its
        // profile; open-new → add+activate minimal settings; secured
        // NEW → open the password entry; unsupported → nothing (the
        // row never even carries a slot).
        let state = Some(wifi::WifiState {
            enabled: true,
            networks: vec![
                wifi::NetworkEntry {
                    ssid: "casa".into(),
                    ssid_bytes: b"casa".to_vec(),
                    strength: 80,
                    security: wifi::Security::Psk,
                    connected: true,
                    saved: true,
                    ap: "/ap/1".into(),
                    device: "/dev/3".into(),
                    saved_path: Some("/saved/1".into()),
                },
                wifi::NetworkEntry {
                    ssid: "office".into(),
                    ssid_bytes: b"office".to_vec(),
                    strength: 70,
                    security: wifi::Security::Psk,
                    connected: false,
                    saved: true,
                    ap: "/ap/2".into(),
                    device: "/dev/3".into(),
                    saved_path: Some("/saved/2".into()),
                },
                wifi::NetworkEntry {
                    ssid: "uni".into(),
                    ssid_bytes: b"uni".to_vec(),
                    strength: 60,
                    security: wifi::Security::Unsupported,
                    connected: false,
                    saved: false,
                    ap: "/ap/3".into(),
                    device: "/dev/3".into(),
                    saved_path: None,
                },
                wifi::NetworkEntry {
                    ssid: "free".into(),
                    ssid_bytes: b"free".to_vec(),
                    strength: 30,
                    security: wifi::Security::Open,
                    connected: false,
                    saved: false,
                    ap: "/ap/4".into(),
                    device: "/dev/3".into(),
                    saved_path: None,
                },
                wifi::NetworkEntry {
                    ssid: "wpa3".into(),
                    ssid_bytes: b"wpa3".to_vec(),
                    strength: 20,
                    security: wifi::Security::Sae,
                    connected: false,
                    saved: false,
                    ap: "/ap/5".into(),
                    device: "/dev/3".into(),
                    saved_path: None,
                },
            ],
        });
        assert_eq!(
            wifi_row_decision(&state, b"casa"),
            WifiRowAction::Disconnect { device: "/dev/3".into() },
            "the connected row disconnects"
        );
        assert_eq!(
            wifi_row_decision(&state, b"office"),
            WifiRowAction::Connect {
                ssid: b"office".to_vec(),
                ap: "/ap/2".into(),
                device: "/dev/3".into(),
                saved_path: Some("/saved/2".into()),
            },
            "a saved profile activates, no password prompt"
        );
        assert_eq!(
            wifi_row_decision(&state, b"free"),
            WifiRowAction::Connect {
                ssid: b"free".to_vec(),
                ap: "/ap/4".into(),
                device: "/dev/3".into(),
                saved_path: None,
            },
            "an open network connects without a prompt"
        );
        assert_eq!(
            wifi_row_decision(&state, b"wpa3"),
            WifiRowAction::OpenEntry {
                ssid: "wpa3".into(),
                ssid_bytes: b"wpa3".to_vec(),
                ap: "/ap/5".into(),
                device: "/dev/3".into(),
                sae: true,
            },
            "a secured NEW network opens the password entry (SAE marked)"
        );
        assert_eq!(
            wifi_row_decision(&state, b"uni"),
            WifiRowAction::Nothing,
            "802.1X is not connectable from the shell"
        );
        assert_eq!(wifi_row_decision(&None, b"casa"), WifiRowAction::Nothing);
    }

    #[test]
    #[test]
    fn the_bar_entry_grab_is_visible_only_while_the_wifi_panel_is_open() {
        // F18 T5 (S6), the grab lesson's classic arm: the password
        // page exists exactly while the Wi-Fi status panel is open —
        // any other panel kind or a closed panel hides it, and the
        // grab must come down (reconcile_wifi_entry_grab's Bar arm).
        assert!(wifi_entry_page_visible_on_bar(Some(render::StatusPanelKind::Wifi)));
        assert!(!wifi_entry_page_visible_on_bar(Some(render::StatusPanelKind::Bluetooth)));
        assert!(!wifi_entry_page_visible_on_bar(Some(render::StatusPanelKind::Power)));
        assert!(!wifi_entry_page_visible_on_bar(None));
    }

    #[test]
    fn status_panel_rows_route_to_the_desktop_panels_same_actions() {
        // F18 T5 (S6): the classic panel's rows route through the SAME
        // slot semantics the desktop popout publishes; a press inside
        // the card without a row consumes (the popout's rule), a press
        // outside closes (the audio panel's rule), and an audio slot
        // (impossible on these pages) stays inert.
        let panel = render::StatusPanelLayout {
            kind: render::StatusPanelKind::Power,
            rect: (0.0, 40.0, 300.0, 200.0),
            page_origin: (10.0, 52.0),
            page_size: (280.0, 176.0),
            rows: vec![
                render::popout::PopoutRow {
                    rect: (20.0, 62.0, 260.0, 32.0),
                    slot: render::popout::Slot::Profile { name: "performance".into() },
                },
                render::popout::PopoutRow {
                    rect: (20.0, 102.0, 260.0, 32.0),
                    slot: render::popout::Slot::EntryCancel,
                },
            ],
        };
        assert_eq!(
            status_panel_press_decision(
                panel.rows.first().map(|row| &row.slot),
                100.0,
                70.0,
                &panel
            ),
            StatusPanelPress::Profile { name: "performance".into() }
        );
        assert_eq!(
            status_panel_press_decision(
                panel.rows.get(1).map(|row| &row.slot),
                100.0,
                110.0,
                &panel
            ),
            StatusPanelPress::WifiEntryCancel
        );
        // Inside the card, on no row: consumed (inert), never a close.
        assert_eq!(
            status_panel_press_decision(None, 100.0, 180.0, &panel),
            StatusPanelPress::Inert
        );
        // Outside the card: the close decision (the wiring's caller
        // reads the same Inert verdict against the rect containment).
        assert_eq!(
            status_panel_press_decision(None, 100.0, 20.0, &panel),
            StatusPanelPress::Inert
        );
    }

    fn wifi_row_presses_resolve_by_raw_ssid_bytes_not_the_lossy_display() {
        // F18 T2: two SSIDs whose LOSSY display strings collide (both
        // carry one invalid byte, both render as U+FFFD). A press must
        // land on the network whose RAW bytes match, never on the
        // first display-string match.
        let state = Some(wifi::WifiState {
            enabled: true,
            networks: vec![
                wifi::NetworkEntry {
                    ssid: "\u{FFFD}".into(),
                    ssid_bytes: b"\xff".to_vec(),
                    strength: 50,
                    security: wifi::Security::Psk,
                    connected: true,
                    saved: false,
                    ap: "/ap/1".into(),
                    device: "/dev/3".into(),
                    saved_path: None,
                },
                wifi::NetworkEntry {
                    ssid: "\u{FFFD}".into(),
                    ssid_bytes: b"\xfe".to_vec(),
                    strength: 40,
                    security: wifi::Security::Open,
                    connected: false,
                    saved: false,
                    ap: "/ap/2".into(),
                    device: "/dev/3".into(),
                    saved_path: None,
                },
            ],
        });
        assert_eq!(
            wifi_row_decision(&state, b"\xff"),
            WifiRowAction::Disconnect { device: "/dev/3".into() },
            "the bytes pick the connected row"
        );
        assert_eq!(
            wifi_row_decision(&state, b"\xfe"),
            WifiRowAction::Connect {
                ssid: b"\xfe".to_vec(),
                ap: "/ap/2".into(),
                device: "/dev/3".into(),
                saved_path: None,
            },
            "the other bytes pick the OTHER row — display strings collide, bytes do not"
        );
        assert_eq!(
            wifi_row_decision(&state, b"zz"),
            WifiRowAction::Nothing,
            "unknown bytes resolve to nothing, never a guess"
        );
    }

    #[test]
    fn scratch_pixmap_is_reused_across_frames_and_cleared() {
        // F15 T10 S5: the bar surface paints into a scratch canvas every
        // frame; the same canvas must come back cleared, and only a size
        // change may allocate a new one.
        let mut scratch: Option<tiny_skia::Pixmap> = None;
        let first = Shell::take_scratch_pixmap(&mut scratch, 400, 40);
        let canvas = first.data().as_ptr();
        scratch = Some(first);

        // Same size: the very same canvas, no allocation at all.
        let before = crate::perf_alloc::snapshot();
        let mut second = Shell::take_scratch_pixmap(&mut scratch, 400, 40);
        let churn = crate::perf_alloc::delta(before, crate::perf_alloc::snapshot());
        assert_eq!(churn.count, 0, "same-size reuse allocated {} chunks", churn.count);
        assert_eq!(second.data().as_ptr(), canvas, "the same canvas must come back");
        assert_eq!((second.width(), second.height()), (400, 40));
        assert!(second.data().iter().all(|&b| b == 0), "the reused canvas must be cleared");
        scratch = Some(second);

        // A changed size reallocates: a correctly-sized fresh canvas.
        let third = Shell::take_scratch_pixmap(&mut scratch, 800, 40);
        assert_eq!((third.width(), third.height()), (800, 40));
        assert_eq!(third.data().len(), (800 * 40 * 4) as usize);
        assert!(third.data().iter().all(|&b| b == 0), "the fresh canvas must be cleared");
    }

    #[test]
    fn drawer_pace_cadence_is_bounded_during_animation_and_exact_at_grace() {
        let motion = desktop::MotionConfig { open_ms: 420, close_ms: 240, leave_ms: 220 };
        // Idle: no wake at all.
        let idle = desktop::drawer::DrawerState::new(motion.clone());
        assert_eq!(drawer_frame_delay(Duration::from_millis(0), &idle), None);
        // Animating: bounded at the 16ms cadence even far from the leg end.
        let mut animating = desktop::drawer::DrawerState::new(motion.clone());
        animating.open_direct(desktop::drawer::Drawer::Dashboard, Duration::from_millis(0));
        assert_eq!(
            drawer_frame_delay(Duration::from_millis(0), &animating),
            Some(Duration::from_millis(16)),
            "the animation paces"
        );
        // Nearer than the cadence: the exact remainder.
        assert_eq!(
            drawer_frame_delay(Duration::from_millis(418), &animating),
            Some(Duration::from_millis(2)),
            "the leg end lands exactly"
        );
        // Overdue: immediate.
        assert_eq!(
            drawer_frame_delay(Duration::from_millis(500), &animating),
            Some(Duration::from_millis(0))
        );
        // Grace-only: no animation, so the exact deadline — never paced.
        // (The peek comes from the edge: only a peeked drawer arms it.)
        let mut grace = desktop::drawer::DrawerState::new(motion);
        grace.edge_enter(desktop::drawer::Drawer::Dashboard, Duration::from_millis(0));
        grace.tick(Duration::from_millis(420));
        grace.edge_leave(desktop::drawer::Drawer::Dashboard, Duration::from_millis(420));
        assert_eq!(
            drawer_frame_delay(Duration::from_millis(420), &grace),
            Some(Duration::from_millis(220)),
            "a lone grace waits for its exact deadline"
        );
    }

    // -- F15 T5 close: model events route the drawer bridge ---------------

    #[test]
    fn toast_rows_gate_on_the_desktop_and_the_notifications_key() {
        let mut notification = notifications::Notification {
            id: 7,
            app_name: "App".into(),
            app_icon: "".into(),
            summary: "Build".into(),
            body: "done".into(),
            urgency: notifications::Urgency::Normal,
            image: None,
            timeout: Some(Duration::from_secs(5)),
        };
        // Desktop + gate on: the daemon's rows, newest first.
        let rows = toast_model_rows(2, true, &[notification.clone()]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 7);
        assert_eq!(rows[0].summary, "Build");
        assert_eq!(rows[0].app_name, "App", "the header line carries the app");
        // The empty app name falls back to the summary (the header rule).
        notification.app_name.clear();
        let rows = toast_model_rows(1, true, &[notification.clone()]);
        assert_eq!(rows[0].app_name, "Build");
        // The classic bar (no frames): an empty stack, the banner's turf.
        assert!(toast_model_rows(0, true, &[notification.clone()]).is_empty());
        // The gate off (the settings toggle): toasts hide live.
        assert!(toast_model_rows(1, false, &[notification]).is_empty());
    }

    #[test]
    fn notification_count_routes_the_drawer_bridge() {
        // A moved unseen count with live desktop frames: the drive runs —
        // the bell badge repaints and an open notifications drawer
        // re-measures over its new card count.
        assert!(model_event_drawer_drive(
            1,
            DrawerModelEvent::Notifications { count_changed: true }
        ));
        // An entry the open center saw: the count did not move, so the
        // boxes cannot have changed — no drive.
        assert!(!model_event_drawer_drive(
            1,
            DrawerModelEvent::Notifications { count_changed: false }
        ));
        // The horizontal bar path (no desktop frames) routes nothing,
        // whatever the count did — the bar behavior is untouched.
        assert!(!model_event_drawer_drive(
            0,
            DrawerModelEvent::Notifications { count_changed: true }
        ));
    }

    #[test]
    fn reload_focus_and_profile_switch_route_the_drawer_bridge() {
        // A reload under a live desktop re-drives the bridge (motion was
        // re-adopted, knobs may have moved the boxes).
        assert!(model_event_drawer_drive(2, DrawerModelEvent::Reload));
        // The Niri model tail (workspace/focus) re-drives too — idle
        // drawers make the drive itself a no-op.
        assert!(model_event_drawer_drive(2, DrawerModelEvent::Focus));
        // Profile switched ON live (0 -> N frames): the fresh set routes.
        assert!(model_event_drawer_drive(1, DrawerModelEvent::Reload));
        // Profile switched OFF live (N -> 0 frames): nothing is left to
        // drive — the horizontal path takes over untouched.
        assert!(!model_event_drawer_drive(0, DrawerModelEvent::Reload));
        assert!(!model_event_drawer_drive(0, DrawerModelEvent::Focus));
    }

    fn ws(output: &str, idx: u32, id: u64) -> NiriWorkspace {
        NiriWorkspace {
            id,
            idx,
            name: None,
            output: output.into(),
            focused: false,
            active: false,
            active_window_id: None,
            urgent: false,
        }
    }

    #[test]
    fn rail_workspace_focus_resolves_the_current_output_list() {
        // ids deliberately differ from idx: the focus must be by STABLE
        // id (non-positional), never an index into a snapshot.
        let workspaces = vec![ws("DP-1", 1, 100), ws("DP-1", 2, 101), ws("eDP-1", 1, 200)];
        // In bounds: THAT workspace of THIS output, by stable id.
        assert_eq!(
            rail_workspace_focus(Some("DP-1"), &workspaces, 0),
            Some(RailWorkspaceFocus::ById { id: 100 })
        );
        assert_eq!(
            rail_workspace_focus(Some("DP-1"), &workspaces, 1),
            Some(RailWorkspaceFocus::ById { id: 101 })
        );
        // The other output's workspaces never leak into the index.
        assert_eq!(
            rail_workspace_focus(Some("eDP-1"), &workspaces, 0),
            Some(RailWorkspaceFocus::ById { id: 200 })
        );
        // Past the end: the padded placeholder slot pairs its output with
        // its own workspace number.
        assert_eq!(
            rail_workspace_focus(Some("DP-1"), &workspaces, 2),
            Some(RailWorkspaceFocus::Placeholder {
                output: "DP-1".into(),
                number: 3
            })
        );
        // A nameless frame targets nothing (the horizontal chip's rule).
        assert_eq!(rail_workspace_focus(None, &workspaces, 0), None);
    }

    #[test]
    fn horizontal_chip_focus_guards_the_unknown_output() {
        // R3-1: known output → nth stable id; nameless/past-end → none.
        let workspaces = vec![ws("DP-1", 1, 100), ws("DP-1", 2, 101), ws("eDP-1", 1, 200)];
        assert_eq!(horizontal_workspace_focus(Some("DP-1"), &workspaces, 0), Some(100));
        assert_eq!(horizontal_workspace_focus(Some("DP-1"), &workspaces, 1), Some(101));
        assert_eq!(horizontal_workspace_focus(Some("eDP-1"), &workspaces, 0), Some(200));
        assert_eq!(horizontal_workspace_focus(None, &workspaces, 0), None);
        assert_eq!(horizontal_workspace_focus(Some("DP-1"), &workspaces, 2), None);
    }

    #[test]
    fn a_real_workspace_focus_is_one_positional_free_command() {
        // The stable id addresses the workspace on its own output wherever
        // focus sits: ONE command, no focus-output pairing, no race. The
        // installed niri rejects the CLI's `--by-id`, so the command is
        // the JSON-IPC `FocusWorkspace` by reference `Id` — the wire shape
        // confirmed on the running compositor (the parent's live round
        // trip was answered `{"Ok":"Handled"}` and workspace 2 took
        // focus).
        assert_eq!(
            niri_focus_workspace_by_id_request(7),
            serde_json::json!({"Action":{"FocusWorkspace":{"reference":{"Id":7}}}})
        );
    }

    #[test]
    fn placeholder_requests_pin_the_v26_wire() {
        // A placeholder slot has no id: its second command targets the
        // index on the freshly focused output (CLI terms:
        // `focus-workspace <INDEX>` — the installed niri rejects
        // `--by-id`).
        assert_eq!(
            niri_focus_workspace_by_index_request(3),
            serde_json::json!({"Action":{"FocusWorkspace":{"reference":{"Index":3}}}})
        );
        // Its first command: niri 26.04 has no focus-output action; the
        // CLI's `focus-monitor <OUTPUT>` maps to `FocusMonitor` by name.
        assert_eq!(
            niri_focus_output_request("DP-1"),
            serde_json::json!({"Action":{"FocusMonitor":{"output":"DP-1"}}})
        );
    }

    /// One real niri-IPC-shaped socket: binds a Unix listener at a
    /// unique path, accepts one connection per configured `reply`, reads
    /// the request line off the wire, answers, closes — and hands back
    /// everything it received for the wire-shape assertions.
    fn spawn_replies(
        path: &str,
        replies: Vec<&'static str>,
    ) -> std::thread::JoinHandle<Vec<String>> {
        let listener = std::os::unix::net::UnixListener::bind(path).expect("bind test socket");
        listener.set_nonblocking(true).expect("unblock test listener");
        std::thread::spawn(move || {
            let mut received = Vec::new();
            for reply in replies {
                // A bounded accept: a command that must NOT fire (the
                // pairing's gated index) leaves nothing to accept, and
                // this thread must not wait forever for it.
                let deadline = Instant::now() + Duration::from_secs(1);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return received;
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("accept test connection: {error}"),
                    }
                };
                let mut line = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut line)
                    .expect("read test request");
                received.push(line);
                stream.write_all(reply.as_bytes()).expect("write test reply");
            }
            received
        })
    }

    /// A unique socket path per test run (no cleanup, no collisions).
    fn ipc_socket_path(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(
            "{}/oh-shell-ipc-{tag}-{}-{nanos}",
            std::env::temp_dir().display(),
            std::process::id()
        )
    }

    #[test]
    fn niri_send_round_trips_one_bounded_line_and_requires_ok() {
        // An actual socket: success is the reply line reporting `Ok` —
        // and the wire carried exactly one JSON line, newline-terminated.
        let path = ipc_socket_path("ok");
        let server = spawn_replies(&path, vec!["{\"Ok\":\"Handled\"}\n"]);
        assert!(niri_send(&path, &niri_focus_workspace_by_id_request(7)));
        assert_eq!(
            server.join().unwrap(),
            vec!["{\"Action\":{\"FocusWorkspace\":{\"reference\":{\"Id\":7}}}}\n"]
        );
        // An `Err` reply is not a success.
        let path = ipc_socket_path("err");
        let server = spawn_replies(&path, vec!["{\"Err\":\"unknown output\"}\n"]);
        assert!(!niri_send(&path, &niri_focus_workspace_by_id_request(7)));
        server.join().unwrap();
        // An empty stream (the server never replies) is not a success.
        let path = ipc_socket_path("eof");
        let server = spawn_replies(&path, vec![]);
        assert!(!niri_send(&path, &niri_focus_workspace_by_id_request(7)));
        server.join().unwrap();
        // Neither is a socket that is not there.
        assert!(!niri_send(
            &ipc_socket_path("missing"),
            &niri_focus_workspace_by_id_request(7)
        ));
    }

    #[test]
    fn placeholder_pairing_gates_the_index_on_the_monitor_round_trip() {
        // Both round trips land, in order: monitor by name, then the
        // index. Each command is its own connection and the second opens
        // only after the first reported `Ok`, so nothing races.
        let path = ipc_socket_path("pair-ok");
        let server = spawn_replies(
            &path,
            vec!["{\"Ok\":\"Handled\"}\n", "{\"Ok\":\"Handled\"}\n"],
        );
        assert!(niri_placeholder_pairing(&path, "DP-1", 3));
        assert_eq!(
            server.join().unwrap(),
            vec![
                "{\"Action\":{\"FocusMonitor\":{\"output\":\"DP-1\"}}}\n",
                "{\"Action\":{\"FocusWorkspace\":{\"reference\":{\"Index\":3}}}}\n"
            ]
        );
        // A failed monitor focus stops the pairing: the index command is
        // never sent — it can never race (or follow) a failed first.
        let path = ipc_socket_path("pair-gate");
        let server = spawn_replies(
            &path,
            vec!["{\"Err\":\"unknown output\"}\n", "{\"Ok\":\"Handled\"}\n"],
        );
        assert!(!niri_placeholder_pairing(&path, "DP-1", 3));
        assert_eq!(
            server.join().unwrap(),
            vec!["{\"Action\":{\"FocusMonitor\":{\"output\":\"DP-1\"}}}\n"]
        );
    }

    #[test]
    fn sway_backend_focus_routes_the_click_commands_over_the_i3_wire() {
        // F17 T1: with SWAYSOCK set the SAME click path speaks the binary
        // i3 protocol instead — a real stable id becomes the
        // positional-free `workspace number N`, a placeholder pad becomes
        // the one `;`-paired output+number command. The fake server reads
        // the raw frame off the wire for the shape assertion.
        let path = ipc_socket_path("sway-focus");
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind sway test socket");
        listener.set_nonblocking(true).expect("unblock sway test listener");
        let server = std::thread::spawn(move || {
            let mut received = Vec::new();
            // Answer up to 3 framed exchanges; a connection is reused for
            // as many frames as the client pipelines on it (the sway
            // placeholder runs its probe and its command on ONE conn).
            let mut current: Option<std::os::unix::net::UnixStream> = None;
            let mut exchanges = 0;
            while exchanges < 3 {
                let mut stream = match current.take() {
                    Some(s) => s,
                    None => {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        loop {
                            match listener.accept() {
                                Ok((stream, _)) => break stream,
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    if Instant::now() >= deadline {
                                        return received;
                                    }
                                    std::thread::sleep(Duration::from_millis(2));
                                }
                                Err(_) => return received,
                            }
                        }
                    }
                };
                let mut head = [0u8; 14];
                if std::io::Read::read_exact(&mut stream, &mut head).is_err() {
                    // The client closed this one (each sway command runs
                    // on its own connection): move on to the next — this
                    // does NOT count as an exchange.
                    continue;
                }
                let len = u32::from_le_bytes(head[6..10].try_into().unwrap());
                let rtype = u32::from_le_bytes(head[10..14].try_into().unwrap());
                let mut payload = vec![0u8; len as usize];
                if std::io::Read::read_exact(&mut stream, &mut payload).is_err() {
                    continue;
                }
                received.push((rtype, String::from_utf8_lossy(&payload).into_owned()));
                // Answer by request type: a GET_WORKSPACES probe gets the
                // live numbers, a RUN_COMMAND gets all-success replies.
                let reply = if rtype == 1 {
                    r#"[{"id":4,"num":1,"name":"1","output":"DP-1"},
                        {"id":8,"num":2,"name":"2","output":"HDMI-A-1"},
                        {"id":10,"num":3,"name":"3","output":"DP-1"}]"#
                } else {
                    r#"[{"success": true}, {"success": true}]"#
                };
                let mut frame = Vec::new();
                frame.extend_from_slice(b"i3-ipc");
                frame.extend_from_slice(&(reply.len() as u32).to_le_bytes());
                frame.extend_from_slice(&rtype.to_le_bytes());
                frame.extend_from_slice(reply.as_bytes());
                if stream.write_all(&frame).is_err() {
                    continue;
                }
                exchanges += 1;
                current = Some(stream);
            }
            received
        });
        unsafe { std::env::set_var("SWAYSOCK", &path) };
        unsafe { std::env::remove_var("NIRI_SOCKET") };
        // The registry carries exactly what a derivation records: id 5 is
        // sway workspace "5" (num 5).
        sway::record_workspace_keys(&[sway::SwayWorkspace {
            id: Some(5),
            num: 5,
            name: Some("5".into()),
            output: Some("DP-1".into()),
            focused: true,
            visible: true,
            urgent: false,
        }]);
        // A real stable id: ONE positional-free command, flag and all.
        assert!(backend_focus(&RailWorkspaceFocus::ById { id: 5 }));
        // A placeholder pad on DP-1: pad ordinal 3 is output-LOCAL, but
        // numbers 1-3 are all taken globally — the command must probe the
        // live numbers and target the free number 4 so it lands on DP-1,
        // never on HDMI-A-1's workspace 2 (verifier #6).
        assert!(backend_focus(&RailWorkspaceFocus::Placeholder {
            output: "DP-1".into(),
            number: 3
        }));
        unsafe { std::env::remove_var("SWAYSOCK") };
        let received = server.join().unwrap();
        assert!(received.contains(&(
            0u32,
            "workspace --no-auto-back-and-forth number 5".to_string()
        )));
        assert!(received.contains(&(1u32, "".to_string())));
        assert!(received.contains(&(
            0u32,
            "focus output \"DP-1\"; workspace --no-auto-back-and-forth number 4".to_string()
        )));
        // Without any socket the decision degrades to a logged false —
        // never a panic, never an exit.
        assert!(!backend_focus(&RailWorkspaceFocus::ById { id: 5 }));
    }

    #[test]
    fn workspace_focus_actions_serialize_fifo_across_clicks() {
        // One FIFO worker (R3-2): while click 1's monitor ack is held,
        // click 2 (stable id) queues — the wire sees Monitor → Index → Id.
        let path = ipc_socket_path("fifo");
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind test socket");
        listener.set_nonblocking(true).expect("unblock test listener");
        let server = std::thread::spawn(move || {
            let accept = |listener: &std::os::unix::net::UnixListener| {
                for _ in 0..500 {
                    if let Ok((stream, _)) = listener.accept() {
                        return Some(stream);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                None
            };
            let read_line = |stream: &mut std::os::unix::net::UnixStream| {
                let mut line = String::new();
                BufReader::new(stream).read_line(&mut line).expect("read test request");
                line
            };
            let mut received = Vec::new();
            let mut held = accept(&listener).expect("monitor connection");
            received.push(read_line(&mut held));
            held_tx.send(()).expect("signal held");
            release_rx.recv_timeout(Duration::from_secs(5)).expect("release");
            held.write_all(b"{\"Ok\":\"Handled\"}\n").expect("ack monitor");
            for _ in 0..2 {
                let Some(mut stream) = accept(&listener) else { break };
                received.push(read_line(&mut stream));
                stream.write_all(b"{\"Ok\":\"Handled\"}\n").expect("reply");
            }
            received
        });
        unsafe { std::env::set_var("NIRI_SOCKET", &path) };
        // Click 1: a placeholder pairing whose monitor ack is held.
        enqueue_workspace_focus(RailWorkspaceFocus::Placeholder { output: "DP-1".into(), number: 3 });
        held_rx.recv_timeout(Duration::from_secs(5)).expect("monitor line received");
        // Click 2 enqueues while click 1 is still held open.
        enqueue_workspace_focus(RailWorkspaceFocus::ById { id: 7 });
        release_tx.send(()).expect("release the ack");
        assert_eq!(
            server.join().unwrap(),
            vec![
                "{\"Action\":{\"FocusMonitor\":{\"output\":\"DP-1\"}}}\n",
                "{\"Action\":{\"FocusWorkspace\":{\"reference\":{\"Index\":3}}}}\n",
                "{\"Action\":{\"FocusWorkspace\":{\"reference\":{\"Id\":7}}}}\n",
            ]
        );
    }

    #[test]
    fn rail_media_press_is_pause_only_until_t6() {
        // Playing with CanPause: pause THAT player, identity and owner
        // verbatim — never the currently-first player (no retargeting).
        assert_eq!(
            rail_media_command("mpd", ":1.2", media::PlaybackStatus::Playing, true),
            Some(media::MediaCommand::Pause {
                identity: "mpd".into(),
                owner: ":1.2".into()
            })
        );
        // Resume is T6's dashboard media tab: a paused player's rail
        // press is inert (documented pause-only).
        assert_eq!(
            rail_media_command("mpd", ":1.2", media::PlaybackStatus::Paused, true),
            None
        );
        // Missing capability or unknown status: inert (a dimmed button).
        assert_eq!(
            rail_media_command("mpd", ":1.2", media::PlaybackStatus::Playing, false),
            None
        );
        assert_eq!(
            rail_media_command("mpd", ":1.2", media::PlaybackStatus::Stopped, true),
            None
        );
    }

    // -- F15 T6: dashboard press routing ----------------------------------

    fn dash_player(identity: &str, status: media::PlaybackStatus) -> media::PlayerState {
        media::PlayerState {
            identity: identity.into(),
            bus_name: format!("org.mpris.MediaPlayer2.{identity}"),
            owner: ":1.2".into(),
            status,
            track: media::TrackMeta {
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

    fn dash_model(players: Vec<media::PlayerState>) -> render::BarModel {
        render::BarModel {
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
            audio: audio::AudioState {
                output: audio::DeviceState {
                    name: Some("test".into()),
                    volume: Some(0.75),
                    muted: false,
                    available: true,
                    reason: None,
                },
                mic: audio::DeviceState {
                    name: Some("test".into()),
                    volume: Some(0.5),
                    muted: true,
                    available: true,
                    reason: None,
                },
                ..Default::default()
            },
            media: players,
            media_art: None,
            spectrum: None,
            audio_mic_stale: false,
            audio_panel: None,
            output_bars: Vec::new(),
            settings: None,
            ..Default::default()
        }
    }

    fn dash_config() -> render::BarConfig {
        eval_bar_config(include_str!("caelestia_ink.toml")).expect("the Ink preset resolves")
    }

    /// The media page's REAL pinned geometry for the model — the slots
    /// ride the exact identity/owner the drawn cards render.
    fn dash_media_layout(model: &render::BarModel) -> render::dashboard::DashLayout {
        let config = dash_config();
        render::dashboard::layout_dashboard(&config, model, render::dashboard::DashTab::Media)
    }

    fn transport_target(
        layout: &render::dashboard::DashLayout,
        wanted: impl Fn(&render::dashboard::DashTarget) -> bool,
    ) -> render::dashboard::DashTarget {
        layout
            .items
            .iter()
            .find(|item| wanted(&item.target))
            .map(|item| item.target.clone())
            .expect("the media page draws the transport")
    }

    #[test]
    fn dashboard_tab_press_repaints_only_a_real_change() {
        let config = dash_config();
        let model = dash_model(vec![dash_player("mpd", media::PlaybackStatus::Playing)]);
        let layout = render::dashboard::layout_dashboard(
            &config,
            &model,
            render::dashboard::DashTab::Dashboard,
        );
        let media_tab = layout
            .items
            .iter()
            .find(|item| {
                matches!(
                    item.target,
                    render::dashboard::DashTarget::Tab(render::dashboard::DashTab::Media)
                )
            })
            .expect("the header draws the Media tab")
            .target
            .clone();
        // A different tab: switch, and the frame repaints once.
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(media_tab.clone())),
                &model,
                render::dashboard::DashTab::Dashboard
            ),
            DashPress::SwitchTab(render::dashboard::DashTab::Media)
        );
        // PRESERVE: the same tab again — consumed, nothing repaints.
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(media_tab)),
                &model,
                render::dashboard::DashTab::Media
            ),
            DashPress::Inert,
            "a same-tab press repaints nothing"
        );
    }

    // -- F15 T8: the launcher page's press decisions ---------------------

    /// Two catalog entries shaped like the F12 discovery: one with every
    /// field, one with no generic name and an empty icon.
    fn launcher_test_apps() -> Vec<launcher_catalog::AppEntry> {
        vec![
            launcher_catalog::AppEntry {
                id: "firefox".into(),
                name: "Firefox".into(),
                icon: "firefox".into(),
                desktop_path: PathBuf::from("/usr/share/applications/firefox.desktop"),
                generic: Some("Web browser".into()),
                keywords: Vec::new(),
            },
            launcher_catalog::AppEntry {
                id: "bare".into(),
                name: "Bare".into(),
                icon: String::new(),
                desktop_path: PathBuf::from("/usr/share/applications/bare.desktop"),
                generic: None,
                keywords: Vec::new(),
            },
        ]
    }

    #[test]
    fn human_app_names_resolve_the_desktop_entry_or_fall_back() {
        // S10: the rail labels the focused window with the desktop
        // entry's human `Name=`, keyed by the app id in both its native
        // and dotted shapes, falling back to the capitalized app id
        // when no entry matches (and never to the window title).
        let mut entries = launcher_test_apps();
        entries.push(launcher_catalog::AppEntry {
            id: "org-foo-App".into(),
            name: "Foo App".into(),
            icon: String::new(),
            desktop_path: PathBuf::from("/usr/share/applications/org/foo/App.desktop"),
            generic: None,
            keywords: Vec::new(),
        });
        let map = app_name_map(&entries);
        // Exact id match (the flat desktop file's stem).
        assert_eq!(human_app_name(&map, "firefox"), "Firefox");
        // The dotted app-id shape of a nested desktop file's id.
        assert_eq!(human_app_name(&map, "org.foo.App"), "Foo App");
        // Case differences never break the match.
        assert_eq!(human_app_name(&map, "Firefox"), "Firefox");
        // No entry: the capitalized app id stands in (pretty_app),
        // still never the window title.
        assert_eq!(human_app_name(&map, "unknown.proc"), "Unknown.proc");
    }

    #[test]
    fn launcher_presses_route_existing_paths_only() {
        // An entry row resolves against the catalog the page was drawn
        // from and carries its desktop path for the launch seam.
        assert_eq!(
            launcher_press_decision(
                Some(desktop::window::LauncherSlot::App("firefox".into())),
                &launcher_test_apps()
            ),
            LauncherPress::Launch {
                key: "firefox".into(),
                desktop_path: PathBuf::from("/usr/share/applications/firefox.desktop")
            }
        );
        // TRIANGULATE: a key the catalog does not list stays inert — a
        // press on a row that already left the drawn set never launches
        // (fail-closed, the drawn-row rule).
        assert_eq!(
            launcher_press_decision(
                Some(desktop::window::LauncherSlot::App("ghost".into())),
                &launcher_test_apps()
            ),
            LauncherPress::Inert
        );
        // F16 T5: an action row carries its id (the wiring runs it).
        assert_eq!(
            launcher_press_decision(
                Some(desktop::window::LauncherSlot::Action("wallpaper".into())),
                &launcher_test_apps()
            ),
            LauncherPress::Action("wallpaper".into())
        );
        // F16 T4: the field routes NOTHING (the keyboard already sits on
        // the strip while the drawer is open — the overlay spawn is
        // gone); off every routable region: inert too.
        assert_eq!(
            launcher_press_decision(None, &launcher_test_apps()),
            LauncherPress::Inert
        );
    }

    #[test]
    fn dashboard_transport_press_binds_the_drawn_player_and_resumes() {
        // Playing: play/pause pauses THAT player — identity and owner
        // verbatim off the drawn card (the never-retarget rule).
        let playing = dash_model(vec![dash_player("mpd", media::PlaybackStatus::Playing)]);
        let play_pause = transport_target(
            &dash_media_layout(&playing),
            |target| matches!(target, render::dashboard::DashTarget::PlayPause { .. }),
        );
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(play_pause.clone())),
                &playing,
                render::dashboard::DashTab::Media
            ),
            DashPress::Command(media::MediaCommand::Pause {
                identity: "mpd".into(),
                owner: ":1.2".into()
            })
        );
        // THE RESUME: a paused player with CanPlay plays — the dashboard
        // side of the rail's pause-only contract (the rail never
        // resumes; the dashboard is where resume lands).
        let paused = dash_model(vec![dash_player("mpd", media::PlaybackStatus::Paused)]);
        let paused_press = transport_target(
            &dash_media_layout(&paused),
            |target| matches!(target, render::dashboard::DashTarget::PlayPause { .. }),
        );
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(paused_press.clone())),
                &paused,
                render::dashboard::DashTab::Media
            ),
            DashPress::Command(media::MediaCommand::Play {
                identity: "mpd".into(),
                owner: ":1.2".into()
            })
        );
        // Capability-gated, exactly the drawn card's dimmed glyphs: a
        // player without CanGoPrevious never sends Previous, one
        // without CanPlay never sends Play.
        let mut limited = dash_player("mpd", media::PlaybackStatus::Paused);
        limited.can_go_previous = false;
        let limited_model = dash_model(vec![limited]);
        let previous = transport_target(
            &dash_media_layout(&limited_model),
            |target| matches!(target, render::dashboard::DashTarget::Previous { .. }),
        );
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(previous)),
                &limited_model,
                render::dashboard::DashTab::Media
            ),
            DashPress::Inert
        );
        let mut mute = dash_player("mpd", media::PlaybackStatus::Paused);
        mute.can_play = false;
        let mute_model = dash_model(vec![mute]);
        let muted_press = transport_target(
            &dash_media_layout(&mute_model),
            |target| matches!(target, render::dashboard::DashTarget::PlayPause { .. }),
        );
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(muted_press)),
                &mute_model,
                render::dashboard::DashTab::Media
            ),
            DashPress::Inert
        );
        // Triangulate: next/previous travel verbatim when capable.
        let next = transport_target(
            &dash_media_layout(&paused),
            |target| matches!(target, render::dashboard::DashTarget::Next { .. }),
        );
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(next.clone())),
                &paused,
                render::dashboard::DashTab::Media
            ),
            DashPress::Command(media::MediaCommand::Next {
                identity: "mpd".into(),
                owner: ":1.2".into()
            })
        );
    }

    #[test]
    fn dashboard_press_never_retargets_a_dead_player() {
        // The drawn card named "gone"; the model now only carries a
        // capable "mpd". The press binds the DRAWN player or nothing —
        // never the model's remaining player (the rail's rule).
        let model = dash_model(vec![dash_player("mpd", media::PlaybackStatus::Playing)]);
        let target = render::dashboard::DashTarget::Next {
            identity: "gone".into(),
            owner: ":9.9".into(),
        };
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Target(target)),
                &model,
                render::dashboard::DashTab::Media
            ),
            DashPress::Inert
        );
    }

    #[test]
    fn dashboard_slider_starts_a_seek_bound_to_the_drawn_player() {
        let mut seeking = dash_player("mpd", media::PlaybackStatus::Playing);
        seeking.can_seek = true;
        seeking.track.track_id = Some("/org/mpris/MediaPlayer2/Track/1".into());
        let model = dash_model(vec![seeking]);
        // A slider press carries the fraction and the exact drawn player:
        // the release commits it (never a retarget).
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Slider {
                    value: 0.25,
                    identity: "mpd".into(),
                    owner: ":1.2".into(),
                }),
                &model,
                render::dashboard::DashTab::Media
            ),
            DashPress::Seek { identity: "mpd".into(), owner: ":1.2".into(), fraction: 0.25 }
        );
        // Without CanSeek the press stays inert.
        let no_seek = dash_model(vec![dash_player("mpd", media::PlaybackStatus::Playing)]);
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Slider {
                    value: 0.5,
                    identity: "mpd".into(),
                    owner: ":1.2".into(),
                }),
                &no_seek,
                render::dashboard::DashTab::Media
            ),
            DashPress::Inert
        );
        // A player that left between draw and press is never replaced by
        // another one.
        assert_eq!(
            dash_press_decision(
                Some(desktop::window::DashSlot::Slider {
                    value: 0.5,
                    identity: "gone".into(),
                    owner: ":9.9".into(),
                }),
                &model,
                render::dashboard::DashTab::Media
            ),
            DashPress::Inert
        );
        // Page pixels outside every routable region route nothing.
        assert_eq!(
            dash_press_decision(None, &model, render::dashboard::DashTab::Media),
            DashPress::Outside
        );
    }

    // -- F15 T7: controls-page press routing -------------------------------

    /// The panels' full model: a live sink at 75%, a muted available mic,
    /// 60% brightness, an open center with two rows and DND off.
    fn panel_model() -> render::BarModel {
        let mut model = dash_model(Vec::new());
        model.brightness = 60.0;
        model.audio.output.volume = Some(0.75);
        model.audio.output.muted = false;
        model.audio.mic.volume = Some(0.5);
        model.audio.mic.muted = true;
        model.notif_center = Some(render::NotifCenterModel {
            dnd: false,
            rows: vec![
                render::CenterRow {
                    summary: "Calendar".into(),
                    detail: "calendar · Ink study".into(),
                    when: "ahora".into(),
                },
                render::CenterRow {
                    summary: "Music".into(),
                    detail: "music · Rain".into(),
                    when: "hace 5 min".into(),
                },
            ],
        });
        model
    }

    #[test]
    fn level_presses_bind_the_real_devices_through_the_gating() {
        let model = panel_model();
        // The volume groove press means SetVolume with the groove
        // fraction, clamped into 0..=1 (the backend clamps again).
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Volume,
                    0.42
                )),
                &model
            ),
            PanelPress::Audio(audio::AudioCommand::SetVolume(audio::Device::Output, 0.42))
        );
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Volume,
                    1.5
                )),
                &model
            ),
            PanelPress::Audio(audio::AudioCommand::SetVolume(audio::Device::Output, 1.0))
        );
        // The mic slider rides the default source.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Mic,
                    0.3
                )),
                &model
            ),
            PanelPress::Audio(audio::AudioCommand::SetVolume(audio::Device::Mic, 0.3))
        );
        // R1-1, the F10 drag-commit rule: an unavailable device never
        // retries — the press consumes silently.
        let mut dead_sink = panel_model();
        dead_sink.audio.output.available = false;
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Volume,
                    0.42
                )),
                &dead_sink
            ),
            PanelPress::Inert,
            "an unavailable sink's level press never sends a command"
        );
        let mut dead_mic = panel_model();
        dead_mic.audio.mic.available = false;
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Mic,
                    0.3
                )),
                &dead_mic
            ),
            PanelPress::Inert
        );
    }

    #[test]
    fn brightness_press_maps_the_gamma_rig_range() {
        let model = panel_model();
        // The groove fraction lands in the rig's 20..=100 percent range —
        // the value store_brightness writes.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Brightness,
                    0.5
                )),
                &model
            ),
            PanelPress::Brightness(60.0)
        );
        // Fractions clamp; garbage fractions too.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Brightness,
                    -0.2
                )),
                &model
            ),
            PanelPress::Brightness(20.0)
        );
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Slider(
                    render::controls::SliderKind::Brightness,
                    f64::NAN
                )),
                &model
            ),
            PanelPress::Brightness(20.0)
        );
    }

    #[test]
    fn mute_presses_follow_the_f10_gating_verbatim() {
        let model = panel_model();
        // A live sink toggles.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Mute {
                    device: audio::Device::Output
                })),
                &model
            ),
            PanelPress::Audio(audio::AudioCommand::ToggleMute(audio::Device::Output))
        );
        // R1-1: a stale mic snapshot never backs a blind mute — even
        // though the drawn slider keeps its live value.
        let mut stale = panel_model();
        stale.audio_mic_stale = true;
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Mute {
                    device: audio::Device::Mic
                })),
                &stale
            ),
            PanelPress::Inert,
            "a stale mic's mute press never retries"
        );
        // A fresh mic toggles.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Mute {
                    device: audio::Device::Mic
                })),
                &model
            ),
            PanelPress::Audio(audio::AudioCommand::ToggleMute(audio::Device::Mic))
        );
        // An unavailable device never retries either.
        let mut dead = panel_model();
        dead.audio.output.available = false;
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Mute {
                    device: audio::Device::Output
                })),
                &dead
            ),
            PanelPress::Inert
        );
    }

    #[test]
    fn corner_presses_route_the_f9_paths() {
        let model = panel_model();
        // The switch flips the daemon's DND.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Dnd)),
                &model
            ),
            PanelPress::Dnd(true)
        );
        // A note press dismisses by index — the F9 center's exact path.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Note { index: 1 })),
                &model
            ),
            PanelPress::DismissNote(1)
        );
        // Clear empties the history while there is something to clear.
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Clear)),
                &model
            ),
            PanelPress::Clear
        );
        // TRIANGULATE: a center that closed between draw and press
        // blinds every corner press (fail-closed against the fresh
        // model, exactly the dashboard's dead-player rule).
        let mut closed = panel_model();
        closed.notif_center = None;
        for target in [
            render::controls::ControlTarget::Dnd,
            render::controls::ControlTarget::Clear,
            render::controls::ControlTarget::Note { index: 0 },
        ] {
            assert_eq!(
                panel_press_decision(Some(desktop::window::PanelSlot::Item(target)), &closed),
                PanelPress::Inert,
                "a closed center routes nothing"
            );
        }
        // And a Clear with nothing to clear stays consumed but inert.
        let mut empty = panel_model();
        empty.notif_center = Some(render::NotifCenterModel { dnd: false, rows: Vec::new() });
        assert_eq!(
            panel_press_decision(
                Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Clear)),
                &empty
            ),
            PanelPress::Inert
        );
    }

    #[test]
    fn session_presses_map_onto_the_existing_power_arms() {
        let model = panel_model();
        let cases = [
            (render::controls::SessionAction::Logout, render::controls::SessionCommand::Logout),
            (render::controls::SessionAction::Suspend, render::controls::SessionCommand::Suspend),
            (render::controls::SessionAction::Reboot, render::controls::SessionCommand::Reboot),
            (render::controls::SessionAction::PowerOff, render::controls::SessionCommand::PowerOff),
        ];
        for (action, command) in cases {
            assert_eq!(
                panel_press_decision(
                    Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Session(action))),
                    &model
                ),
                PanelPress::Session(command)
            );
            // Every routed command lands on run_power_action's own arm.
            assert!(command.power_action() <= 3);
        }
        // Lock and Hibernate have no existing command path: the presses
        // stay inert, never a new command path (the module docs).
        for action in [
            render::controls::SessionAction::Lock,
            render::controls::SessionAction::Hibernate,
        ] {
            assert_eq!(
                panel_press_decision(
                    Some(desktop::window::PanelSlot::Item(render::controls::ControlTarget::Session(action))),
                    &model
                ),
                PanelPress::Inert
            );
        }
        // Page pixels outside every routable region route nothing.
        assert_eq!(panel_press_decision(None, &model), PanelPress::Outside);
    }

    #[test]
    fn rail_mute_press_gates_each_device() {
        let device = |available: bool| audio::DeviceState {
            name: Some("test".into()),
            volume: Some(0.5),
            muted: false,
            available,
            reason: None,
        };
        let live = audio::AudioState {
            output: device(true),
            mic: device(true),
                    ..Default::default()
};
        // Healthy devices toggle.
        assert_eq!(
            rail_mute_request(&live, false, audio::Device::Output),
            Some(audio::AudioCommand::ToggleMute(audio::Device::Output))
        );
        assert_eq!(
            rail_mute_request(&live, false, audio::Device::Mic),
            Some(audio::AudioCommand::ToggleMute(audio::Device::Mic))
        );
        // R1-1: a stale mic snapshot never backs a blind mute.
        assert_eq!(rail_mute_request(&live, true, audio::Device::Mic), None);
        // An unavailable device never retries (the output is exempt from
        // staleness, not from availability).
        let mut dead_output = live.clone();
        dead_output.output.available = false;
        assert_eq!(rail_mute_request(&dead_output, false, audio::Device::Output), None);
        let mut dead_mic = live.clone();
        dead_mic.mic.available = false;
        assert_eq!(rail_mute_request(&dead_mic, false, audio::Device::Mic), None);
    }

    #[test]
    fn rail_tray_press_targets_the_drawn_item_or_nothing() {
        let items = vec![tray::TrayItem {
            key: "nm-applet".into(),
            service: "org.kde.StatusNotifierItem-100".into(),
            owner: ":1.5".into(),
            path: "/StatusNotifierItem".into(),
            id: "nm-applet".into(),
            title: "Network".into(),
            status: tray::TrayStatus::Active,
            icon_pixmap: Vec::new(),
            icon_name: "network-wireless-symbolic".into(),
            menu: None,
        }];
        // The drawn chip's key activates that exact item.
        assert_eq!(
            rail_tray_request(&items, "nm-applet"),
            Some(ActivateRequest {
                service: "org.kde.StatusNotifierItem-100".into(),
                path: "/StatusNotifierItem".into(),
            })
        );
        // An item retired between draw and press: inert, never a lookup
        // by stale state.
        assert_eq!(rail_tray_request(&items, "gone"), None);
    }

    #[test]
    fn reload_output_filter_respects_the_output_pin() {
        let outputs = std::collections::BTreeMap::from([
            ("DP-1".to_string(), config::OutputConfig::default()),
            ("eDP-1".to_string(), config::OutputConfig::default()),
        ]);
        // Unpinned: every config-enabled output passes.
        assert!(output_in_reload(Some("DP-1"), None, &outputs));
        assert!(output_in_reload(Some("eDP-1"), None, &outputs));
        // Pinned to DP-1: eDP-1 must not get a surface set, however the
        // config feels about it.
        assert!(output_in_reload(Some("DP-1"), Some("DP-1"), &outputs));
        assert!(!output_in_reload(Some("eDP-1"), Some("DP-1"), &outputs));
        // A pin naming a missing output admits nothing.
        assert!(!output_in_reload(Some("DP-1"), Some("HDMI-A-1"), &outputs));
        // The config's disabled outputs stay out either way.
        let mut off = std::collections::BTreeMap::from([
            ("DP-1".to_string(), config::OutputConfig { enabled: false }),
        ]);
        assert!(!output_in_reload(Some("DP-1"), Some("DP-1"), &off));
        assert!(!output_in_reload(Some("DP-1"), None, &off));
    }

    // F15 T1: the Caelestia Ink desktop preset through the shared pipeline.

    #[test]
    fn caelestia_ink_preset_resolves_through_the_reload_pipeline() {
        // The exact candidate pipeline that startup and live reload share:
        // either the whole document resolves or the caller keeps what it
        // had.
        let config = eval_bar_config(include_str!("caelestia_ink.toml"))
            .expect("the Ink preset resolves as a whole document");
        let desktop = &config.document.desktop;
        assert!(desktop.enabled, "the preset enables the desktop profile");
        assert!(desktop.hot_edges);
        assert_eq!(desktop.rail.width, 60);
        assert_eq!(desktop.rail.groups.len(), 3);
        assert_eq!(desktop.frame.border, 6);
        assert_eq!(desktop.frame.screen_radius, 12);
        assert_eq!(desktop.frame.drawer_radius, 25);
        assert_eq!(
            (desktop.motion.open_ms, desktop.motion.close_ms, desktop.motion.leave_ms),
            (420, 240, 220)
        );
        assert_eq!(desktop.fonts.sans, "Rubik");
        assert_eq!(desktop.fonts.mono, "Cascadia Code");
        assert_eq!(desktop.fonts.fallback, "Noto Sans");
    }

    #[test]
    fn invalid_desktop_bound_rejected_by_the_reload_candidate() {
        let err = eval_bar_config("[desktop]\n[desktop.rail]\nwidth = 999\n")
            .expect_err("an out-of-range knob must fail the reload candidate");
        assert!(err.contains("desktop.rail.width"), "error names the knob: {err}");
    }

    #[test]
    fn broken_desktop_config_keeps_the_running_config_on_reload() {
        // The running config resolves fine...
        eval_bar_config("[module.clock]\ntype = \"clock\"\n[[slot]]\nmodules = [\"clock\"]\n")
            .expect("the running config resolves");
        // ...and the broken candidate is rejected whole by the reload
        // gate, so `reload_config` keeps whatever was running.
        let err = watch::try_reload("[desktop]\n[desktop.rail]\nwidth = 999\n", eval_bar_config)
            .expect_err("a candidate with an out-of-range knob is rejected");
        assert!(err.to_string().contains("desktop.rail.width"), "{err}");
    }

    #[test]
    fn osd_style_takes_its_dim_from_the_theme_muted_token() {
        // The OSD's dim (unknown-level/muted emphasis) is the theme's muted
        // token — the same readable secondary ink the panels draw with.
        // Default theme: muted IS the historic blend, so the pill is
        // byte-identical to the F13 look.
        let default = osd_style(&theme::Theme::tokyo_night());
        assert_eq!(default.dim, [0x89, 0x90, 0xb0, 0xff]);
        let mut ink = theme::Theme::tokyo_night();
        ink.bg = theme::Rgba::rgb(0xfc, 0xf5, 0xf3);
        ink.fg = theme::Rgba::rgb(0x25, 0x1b, 0x1a);
        ink.accent = theme::Rgba::rgb(0x8a, 0x41, 0x36);
        ink.hover = theme::Rgba::rgb(0xf1, 0xdc, 0xd8);
        ink.card = theme::Rgba::rgb(0xf8, 0xe7, 0xe4);
        ink.muted = theme::Rgba::rgb(0x76, 0x62, 0x5f);
        ink.on_accent = theme::Rgba::rgb(0xff, 0xf8, 0xf6);
        let style = osd_style(&ink);
        assert_eq!(style.dim, [0x76, 0x62, 0x5f, 0xff], "dim follows muted");
        assert_eq!(style.bg, [0xfc, 0xf5, 0xf3, 0xff]);
        assert_eq!(style.hover, [0xf1, 0xdc, 0xd8, 0xff]);
    }

    #[test]
    fn osd_dim_stays_readable_on_a_four_token_light_theme() {
        // Verifier scenario: a config declaring only the ink core colors
        // must derive ITS OWN muted — the OSD dim follows (#6d6362, ~4.9:1
        // on paper), never Tokyo Night's fixed #8990b0 (2.92:1 on paper).
        let ink = theme::Theme::from_toml(
            "[tokens]\nbg = \"#fcf5f3\"\nfg = \"#251b1a\"\naccent = \"#8a4136\"\nhover = \"#f1dcd8\"\n",
        )
        .expect("four-token ink theme resolves");
        assert_eq!(osd_style(&ink).dim, [0x6d, 0x64, 0x62, 0xff]);
    }

    #[test]
    fn audio_events_from_old_generations_never_apply() {
        // Startup: generation 1 spawns and its snapshots apply.
        let mut generation = 1;
        assert!(audio_event_is_current(1, generation));

        // Config drops the audio module: the backend stops, but its
        // in-flight snapshot may still sit in the shared channel. The
        // generation moved on, so it must never apply.
        generation += 1;
        assert!(
            !audio_event_is_current(1, generation),
            "stale snapshot after disable"
        );

        // Re-enable: a new generation spawns; ordering in the channel is
        // unspecified, so BOTH straggler generations must be rejected and
        // only the running one accepted — deterministically.
        generation += 1;
        assert!(audio_event_is_current(3, generation));
        assert!(!audio_event_is_current(1, generation), "gen-1 straggler after re-enable");
        assert!(!audio_event_is_current(2, generation), "disabled-generation straggler");
    }

    #[test]
    fn auto_hide_rule_matches_full_width_tiles() {
        assert!(auto_hide_wanted(Some(1440.0), 1440.0));
        assert!(auto_hide_wanted(Some(1424.0), 1440.0)); // gaps eat a few px
        assert!(!auto_hide_wanted(Some(1080.0), 1440.0)); // 3/4 column
        assert!(!auto_hide_wanted(Some(720.0), 1440.0));
        assert!(!auto_hide_wanted(None, 1440.0)); // no tile info: show
        assert!(!auto_hide_wanted(Some(1440.0), 0.0)); // no size yet: show
    }

    #[test]
    fn focused_app_derives_per_output() {
        let workspaces = vec![
            NiriWorkspace {
                urgent: false,
                id: 11,
                idx: 1,
                name: None,
                output: "DP-2".into(),
                focused: false,
                active: true,
                active_window_id: Some(8),
            },
            NiriWorkspace {
                urgent: false,
                id: 12,
                idx: 1,
                name: None,
                output: "HDMI-A-2".into(),
                focused: false,
                active: true,
                active_window_id: Some(2),
            },
        ];
        let mut windows = std::collections::HashMap::new();
        windows.insert(
            8,
            niri::Window {
                id: 8,
                title: Some("Brave".into()),
                app_id: Some("brave-origin".into()),
                pid: Some(1),
                workspace_id: Some(1),
                is_focused: true,
                is_urgent: false,
                layout: None,
            },
        );
        windows.insert(
            2,
            niri::Window {
                id: 2,
                title: Some("Editor".into()),
                app_id: Some("nvim".into()),
                pid: Some(2),
                workspace_id: Some(1),
                is_focused: true,
                is_urgent: false,
                layout: None,
            },
        );
        assert_eq!(
            focused_app_for_output(&workspaces, &windows, "DP-2"),
            Some(("brave-origin".to_string(), Some("Brave".into())))
        );
        assert_eq!(
            focused_app_for_output(&workspaces, &windows, "HDMI-A-2"),
            Some(("nvim".to_string(), Some("Editor".into())))
        );
        // The output's focused workspace is empty: no app, not another
        // output's app.
        let only_dp2: Vec<NiriWorkspace> = workspaces
            .iter()
            .filter(|ws| ws.output == "DP-2")
            .cloned()
            .collect();
        assert_eq!(focused_app_for_output(&only_dp2, &windows, "HDMI-A-2"), None);
        // A workspace whose active window is not in the map (closed race):
        // no app rather than a stale one.
        let dangling = vec![NiriWorkspace {
            urgent: false,
            id: 13,
            idx: 1,
            name: None,
            output: "DP-2".into(),
            focused: false,
            active: true,
            active_window_id: Some(999),
        }];
        assert_eq!(focused_app_for_output(&dangling, &windows, "DP-2"), None);
    }

    #[test]
    fn workspace_chips_model_sorts_by_idx_and_maps_fields() {
        let list = vec![
            niri::Workspace {
                id: 9,
                idx: 2,
                name: Some("dev".into()),
                output: "DP-2".into(),
                is_urgent: false,
                is_active: false,
                is_focused: true,
                active_window_id: None,
            },
            niri::Workspace {
                id: 7,
                idx: 1,
                name: None,
                output: "HDMI-A-2".into(),
                is_urgent: false,
                is_active: true,
                is_focused: false,
                active_window_id: None,
            },
        ];
        let chips = workspace_chips_model(list);
        assert_eq!(chips.len(), 2);
        // niri reports creation order; the bar shows by idx. `focused`
        // mirrors is_focused verbatim — the per-output highlight uses
        // `active` later, in the bar model (niri's is_focused is global).
        assert_eq!(chips[0].idx, 1);
        assert_eq!(chips[0].output, "HDMI-A-2");
        assert_eq!(chips[0].name, None);
        assert!(!chips[0].focused);
        assert_eq!(chips[1].idx, 2);
        assert_eq!(chips[1].name.as_deref(), Some("dev"));
        assert!(chips[1].focused);
    }

    #[test]
    fn workspace_urgency_maps_and_patches() {
        // WorkspacesChanged carries is_urgent: the model copies it.
        let list = vec![
            niri::Workspace {
                id: 5,
                idx: 1,
                name: None,
                output: "DP-2".into(),
                is_urgent: true,
                is_active: true,
                is_focused: false,
                active_window_id: None,
            },
            niri::Workspace {
                id: 6,
                idx: 2,
                name: None,
                output: "DP-2".into(),
                is_urgent: false,
                is_active: false,
                is_focused: false,
                active_window_id: None,
            },
        ];
        let mut chips = workspace_chips_model(list);
        assert!(chips[0].urgent);
        assert!(!chips[1].urgent);

        // WorkspaceUrgencyChanged patches only the named workspace; an
        // unknown id is a no-op.
        patch_workspace_urgency(&mut chips, 6, true);
        assert!(chips[1].urgent);
        assert!(chips[0].urgent, "patching id 6 must not touch id 5");
        patch_workspace_urgency(&mut chips, 5, false);
        assert!(!chips[0].urgent);
        assert!(chips[1].urgent, "clearing id 5 must not clear id 6");
        patch_workspace_urgency(&mut chips, 99, true);
        assert!(!chips[0].urgent);
        assert!(chips[1].urgent, "unknown id must be a no-op");
    }

    #[test]
    #[test]
    fn bar_canvas_pool_bytes_matches_the_canvas_formula() {
        // 1680-wide output at scale 1, 40px bar, 2 slots.
        assert_eq!(bar_canvas_pool_bytes(1680, 1, 40, 2), 1680 * 40 * 4 * 2);
        // HiDPI: both dimensions scale (1440x80 buffer, 4B, 2 slots).
        assert_eq!(bar_canvas_pool_bytes(1440, 2, 40, 2), 1440 * 2 * 40 * 2 * 4 * 2);
    }

    #[test]
    fn relative_time_buckets() {
        let now = Instant::now();
        assert_eq!(relative_time(now, now), "ahora");
        assert_eq!(relative_time(now - Duration::from_secs(90), now), "hace 1 min");
        assert_eq!(relative_time(now - Duration::from_secs(7200), now), "hace 2 h");
        assert_eq!(
            relative_time(now - Duration::from_secs(3 * 86_400), now),
            "hace 3 d"
        );
    }

    #[test]
    #[test]
    fn ws_chip_hit_test() {
        // Chips: padding 10, width 26, gap 4 → columns [10,36), [40,66).
        let at = |x: f32| ws_chip_index_at(x, 0.0, 26.0, 4.0, 10.0, 2);
        assert_eq!(at(10.0), Some(0));
        assert_eq!(at(35.9), Some(0));
        assert_eq!(at(40.0), Some(1));
        assert_eq!(at(65.9), Some(1));
        assert_eq!(at(36.0), None, "between-chip gap is a dead zone");
        assert_eq!(at(9.9), None, "left padding is a dead zone");
        assert_eq!(at(66.0), None, "trailing padding is a dead zone");
        assert_eq!(ws_chip_index_at(40.0, 0.0, 26.0, 4.0, 10.0, 1), None, "past the last chip");
    }

    #[test]
    fn workspace_switch_recomputes_the_hide_rule() {
        // F7 bug report: switching to an EMPTY workspace left the bar
        // hidden because the active flags never moved. DP-2: ws1 active
        // (brave full-width), ws2 empty. Activating ws2 must demote ws1
        // (same output only) so the rule shows the bar again.
        let mut workspaces = vec![
            NiriWorkspace {
                id: 1,
                idx: 1,
                name: None,
                output: "DP-2".into(),
                focused: true,
                active: true,
                active_window_id: Some(6),
                urgent: false,
            },
            NiriWorkspace {
                id: 4,
                idx: 2,
                name: None,
                output: "DP-2".into(),
                focused: false,
                active: false,
                active_window_id: None,
                urgent: false,
            },
            NiriWorkspace {
                id: 2,
                idx: 1,
                name: None,
                output: "HDMI-A-2".into(),
                focused: false,
                active: true,
                active_window_id: Some(3),
                urgent: false,
            },
        ];
        apply_workspace_activated(&mut workspaces, 4, true);
        assert!(workspaces[1].active, "ws2 becomes active");
        assert!(!workspaces[0].active, "ws1 demoted (same output)");
        assert!(workspaces[2].active, "HDMI's active workspace untouched");

        // Unknown id: no-op (no workspace is demoted either).
        apply_workspace_activated(&mut workspaces, 99, true);
        assert!(workspaces[1].active && workspaces[2].active);
        assert!(!workspaces[0].active);

        // focused=false only clears the named workspace.
        apply_workspace_activated(&mut workspaces, 4, false);
        assert!(!workspaces[1].active);
        assert!(!workspaces[0].active, "ws1 stays demoted");
    }

    #[test]
    fn tray_menu_popup_defaults_on_and_can_be_disabled() {
        let on = eval_bar_config("[module.tray]\ntype = \"tray\"\n").expect("valid");
        assert!(tray_menu_enabled(&on.document));
        let off =
            eval_bar_config("[module.tray]\ntype = \"tray\"\nmenu = false\n").expect("valid");
        assert!(!tray_menu_enabled(&off.document));
    }

    #[test]
    fn broken_config_source_is_rejected_whole() {
        // Invalid TOML, a bad token, and an unknown module all reject the
        // candidate: the caller keeps the running config.
        assert!(eval_bar_config("[tokens]\nbg = ").is_err());
        assert!(eval_bar_config("[tokens]\nbg = #[not a color\n").is_err());
        assert!(eval_bar_config("[[slot]]\nmodules = [\"missing\"]\n").is_err());
    }

    #[test]
    fn valid_config_source_is_used() {
        let config = eval_bar_config("[tokens]\nbg = \"#000000\"\n").expect("valid config");
        let ctx = config.document.eval_context().expect("tokens resolve");
        assert_eq!(
            ctx.token("bg"),
            Some(&config::Value::Color(config::Color::rgb(0, 0, 0)))
        );
    }

    #[test]
    fn notifications_daemon_does_not_spawn_on_the_default_config() {
        let config = default_bar_config();
        assert!(!config.theme.notifications.enabled);
    }

    #[test]
    fn notifications_gate_is_read_from_the_source() {
        let config = eval_bar_config(
            "[notifications]\nenabled = true\n\n[tokens]\nbg = \"#000000\"\n",
        )
        .expect("valid config");
        assert!(config.theme.notifications.enabled);
        let config =
            eval_bar_config("[notifications]\nenabled = false\n").expect("valid config");
        assert!(!config.theme.notifications.enabled);
    }

    #[test]
    fn reload_debounce_fires_only_after_a_quiet_window() {
        let base = Instant::now();
        let mut debounce = ReloadDebounce::default();
        assert_eq!(debounce.tick(base, RELOAD_QUIET), ReloadTick::Idle);

        debounce.changed(base);
        assert!(debounce.is_pending());
        assert_eq!(
            debounce.tick(base, RELOAD_QUIET),
            ReloadTick::Waiting(RELOAD_QUIET)
        );
        assert_eq!(
            debounce.tick(base + Duration::from_millis(299), RELOAD_QUIET),
            ReloadTick::Waiting(Duration::from_millis(1))
        );
        assert_eq!(
            debounce.tick(base + RELOAD_QUIET, RELOAD_QUIET),
            ReloadTick::Fire
        );
        assert!(!debounce.is_pending());
        assert_eq!(
            debounce.tick(base + RELOAD_QUIET * 2, RELOAD_QUIET),
            ReloadTick::Idle
        );

        // A new change inside the window restarts it.
        debounce.changed(base);
        debounce.changed(base + Duration::from_millis(200));
        assert_eq!(
            debounce.tick(base + RELOAD_QUIET, RELOAD_QUIET),
            ReloadTick::Waiting(Duration::from_millis(200))
        );
        assert_eq!(
            debounce.tick(base + Duration::from_millis(500), RELOAD_QUIET),
            ReloadTick::Fire
        );
    }

    #[test]
    fn config_source_decides_between_file_watch_and_embedded() {
        assert_eq!(
            config_source(Some("/tmp/oh.toml")),
            ConfigSource::File("/tmp/oh.toml".to_string())
        );
        assert_eq!(config_source(None), ConfigSource::Embedded);
        assert_eq!(config_source(Some("")), ConfigSource::Embedded);
    }

    // -- Verifier L8 fixes (S2/S3) -----------------------------------------

    #[test]
    fn a_window_without_app_id_feeds_its_title_to_the_rail() {
        // Verifier S2 #1: a focused leaf with no app_id (a Wayland client
        // that never set one) was dropped whole, so the rail showed
        // "Desktop" although the title was known. The title IS the app
        // identity fallback: the column shows it, and the icon falls back
        // to the desktop glyph.
        let workspaces = vec![NiriWorkspace {
            urgent: false,
            id: 3,
            idx: 1,
            name: None,
            output: "DP-2".into(),
            focused: false,
            active: true,
            active_window_id: Some(8),
        }];
        let mut windows = std::collections::HashMap::new();
        windows.insert(
            8,
            niri::Window {
                id: 8,
                title: Some("cfg — kitty".into()),
                app_id: None,
                pid: Some(9),
                workspace_id: Some(3),
                is_focused: true,
                is_urgent: false,
                layout: None,
            },
        );
        assert_eq!(
            focused_app_for_output(&workspaces, &windows, "DP-2"),
            Some(("cfg — kitty".to_string(), Some("cfg — kitty".into()))),
            "a title-only window must surface its title, not vanish"
        );
        // Both absent: "Desktop" stays the honest answer.
        windows.insert(
            8,
            niri::Window {
                id: 8,
                title: None,
                app_id: None,
                pid: Some(9),
                workspace_id: Some(3),
                is_focused: true,
                is_urgent: false,
                layout: None,
            },
        );
        assert_eq!(focused_app_for_output(&workspaces, &windows, "DP-2"), None);
    }

    #[test]
    fn startup_loads_the_saved_home_config_without_the_env_var() {
        // Verifier S3 #8: the panel's fallback target
        // (~/.config/oh-shell/config.toml) was written but never LOADED,
        // so a choice made in the panel silently vanished on restart.
        // Without OH_SHELL_CONFIG the saved file loads when it exists;
        // the embedded default otherwise.
        let dir = std::env::temp_dir().join(format!(
            "oh-startup-cfg-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let saved = dir.join("config.toml");
        std::fs::write(&saved, "[tokens]\nbg = \"#101010\"\n").expect("seed");

        // The env var wins whenever it names anything.
        assert_eq!(
            startup_config_path(Some("/tmp/env.toml"), Some(&saved)),
            Some("/tmp/env.toml".to_string())
        );
        // No env var: the saved file loads.
        assert_eq!(
            startup_config_path(None, Some(&saved)),
            Some(saved.to_string_lossy().into_owned())
        );
        // An empty env var counts as unset.
        assert_eq!(
            startup_config_path(Some(""), Some(&saved)),
            Some(saved.to_string_lossy().into_owned())
        );
        // No saved file: embedded default (None = load_bar_config's
        // built-in path).
        let missing = dir.join("absent/config.toml");
        assert_eq!(startup_config_path(None, Some(&missing)), None);
        // A saved file that is a DIRECTORY is not a config.
        std::fs::create_dir_all(&missing).expect("dir");
        assert_eq!(startup_config_path(None, Some(&missing)), None);

        // The degrade contract: a BROKEN saved file must not exit or
        // panic — load_bar_config logs and falls back to the embedded
        // default.
        let broken = dir.join("broken.toml");
        std::fs::write(&broken, "[tokens\nbg = \"#000000\"").expect("seed broken");
        let config = load_bar_config(Some(broken.to_str().expect("utf8")));
        assert_eq!(
            config.document.bar.height,
            render::BarConfig::default().document.bar.height,
            "broken file degrades to the embedded default"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_settings_sheet_draws_only_after_its_configure() {
        // Verifier S3 #4: the sheet attached a buffer sized from the
        // REQUEST before the compositor's configure arrived (also on
        // remap) — a layer-shell protocol error risk. The draw size is
        // Some only once the configure matches the request.
        let wanted = (360u32, 588u32);
        assert_eq!(settings_draw_size(None, wanted), None, "never before the first configure");
        assert_eq!(
            settings_draw_size(Some((360, 588)), wanted),
            Some((360, 588)),
            "the matching configure is the draw license"
        );
        assert_eq!(
            settings_draw_size(Some((360, 620)), wanted),
            None,
            "a stale configure for another size keeps waiting"
        );
    }

    #[test]
    fn every_desktop_close_parks_the_sheet_and_the_reopen_runs_a_fresh_map_cycle() {
        // S5 («la pestaña de settings en calestia abrio solo 1 vez,
        // luego no»): every desktop close path funnels into
        // `close_desktop_settings`, which parks the sheet (1x1 +
        // null-buffer unmap) and raises `settings_parked`. The next open
        // must then re-arm the compositor's configure handshake — the
        // fresh null commit — before the resize commit, whatever the
        // close path was and whatever size was configured before. The
        // paths: the panel's X button and an outside left press (both
        // through `close_settings_panel`), a right press, a drawer press
        // (mutual exclusivity), the tray menu, the notification/audio
        // panels, the frame's removal (hotplug) and the style switch's
        // profile change — all park; only the compositor closing the
        // surface drops it entirely (creation path, no park flag).
        let wanted = (360u32, 644u32);
        // Parked after ANY close: the full cycle, even when the stale
        // configure happens to match the wanted size (a bare resize on
        // an unmapped surface is the dead handshake).
        assert_eq!(
            settings_reuse_plan(true, Some(wanted), wanted),
            (true, true),
            "parked sheet: fresh null commit + resize whatever was configured"
        );
        assert_eq!(
            settings_reuse_plan(true, None, wanted),
            (true, true),
            "parked sheet with a reset configure runs the same cycle"
        );
        assert_eq!(
            settings_reuse_plan(true, Some((1, 1)), wanted),
            (true, true),
            "parked sheet right after the 1x1 park runs the same cycle"
        );
        // A live sheet (gear pressed while the panel is open) never
        // re-arms: it only resizes on a real size change.
        assert_eq!(
            settings_reuse_plan(false, Some(wanted), wanted),
            (false, false),
            "same-size reopen only redraws"
        );
        assert_eq!(
            settings_reuse_plan(false, Some((1, 1)), wanted),
            (false, true),
            "a live sheet resizes when the size changed"
        );
        assert_eq!(
            settings_reuse_plan(false, None, wanted),
            (false, true),
            "an unconfigured live sheet waits for its configure"
        );
    }

    /// A smithay-faithful model of the compositor side of one layer
    /// surface — the layer shell niri 26.04 actually links (smithay @
    /// ff5fa7d, src/wayland/shell/wlr_layer/mod.rs, `pre_commit_hook`):
    ///
    /// * pending layer state starts at the DEFAULTS on a fresh surface
    ///   (no anchors, 0x0);
    /// * set_anchor/set_size write the pending state;
    /// * EVERY commit validates the pending state first: `width 0
    ///   requested without setting left and right anchors` (the exact
    ///   string in the installed niri binary and in the live crash log
    ///   /tmp/oh-f17/crash-bongo.log), likewise for height/top+bottom;
    /// * a commit that unmaps (surface had a buffer, commits without
    ///   one) RESETS the pending state to the defaults — the
    ///   `got_unmapped` branch's `role.reset()` plus
    ///   `*guard_layer.pending() = Default::default()`. A first commit
    ///   without a buffer does NOT count as an unmap (smithay keeps the
    ///   waybar reproducer working). The reset drops the PENDING LAYER
    ///   too: smithay @ ff5fa7d writes the whole `Default::default()`,
    ///   so a remapped surface's pending layer is `Layer::Background`
    ///   (the enum's default) until a `set_layer` request rides a
    ///   commit — a remap that skips `set_layer` opens UNDER the
    ///   windows (S22). Current smithay master preserves `pending.layer`
    ///   across the unmap; niri 26.04 links ff5fa7d, which does not.
    ///
    /// The ack_configure gate is outside this model: the L32 crash fires
    /// in the size validation, before any configure bookkeeping.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct LayerServerModel {
        anchor_top: bool,
        anchor_bottom: bool,
        anchor_left: bool,
        anchor_right: bool,
        width: u32,
        height: u32,
        /// The compositor's pending layer: Background until a set_layer
        /// request lands, and Background again after every unmap.
        pending_layer: Layer,
        mapped: bool,
        protocol_error: Option<&'static str>,
    }

    impl Default for LayerServerModel {
        fn default() -> Self {
            Self {
                anchor_top: false,
                anchor_bottom: false,
                anchor_left: false,
                anchor_right: false,
                width: 0,
                height: 0,
                pending_layer: Layer::Background,
                mapped: false,
                protocol_error: None,
            }
        }
    }

    impl LayerServerModel {
        fn set_anchor_top(&mut self) {
            self.anchor_top = true;
            self.anchor_bottom = false;
            self.anchor_left = false;
            self.anchor_right = false;
        }

        /// The `set_layer` request: double-buffered, applied on commit.
        fn set_layer(&mut self, layer: Layer) {
            self.pending_layer = layer;
        }

        fn set_size(&mut self, width: u32, height: u32) {
            self.width = width;
            self.height = height;
        }

        fn commit(&mut self, with_buffer: bool) {
            if self.protocol_error.is_some() {
                return; // a poisoned surface raises nothing further
            }
            if self.width == 0 && !(self.anchor_left && self.anchor_right) {
                self.protocol_error =
                    Some("width 0 requested without setting left and right anchors");
                return;
            }
            if self.height == 0 && !(self.anchor_top && self.anchor_bottom) {
                self.protocol_error =
                    Some("height 0 requested without setting top and bottom anchors");
                return;
            }
            let got_unmapped = self.mapped && !with_buffer;
            self.mapped = with_buffer;
            if got_unmapped {
                // role.reset() + `*guard_layer.pending() =
                // Default::default()` — the pending layer falls back to
                // Background with everything else (smithay @ ff5fa7d).
                self.anchor_top = false;
                self.anchor_bottom = false;
                self.anchor_left = false;
                self.anchor_right = false;
                self.width = 0;
                self.height = 0;
                self.pending_layer = Layer::Background;
            }
        }
    }

    /// Replays one sheet open's wire order against the server model.
    /// Mirrors the production interpreter in
    /// [`Shell::ensure_settings_surface`]: what it puts on the wire,
    /// this puts in the model — they change together or the replay lies.
    fn replay_sheet_open(server: &mut LayerServerModel, steps: &[SheetStep]) {
        for step in steps {
            match *step {
                SheetStep::CreationState => {
                    // Mirrors the production interpreter's CreationState
                    // arm request for request: anchor AND the layer
                    // (S22 — the unmap reset drops the layer too).
                    server.set_anchor_top();
                    server.set_layer(Layer::Top);
                }
                SheetStep::Size(w, h) => server.set_size(w, h),
                SheetStep::AttachNone => {}
                SheetStep::Commit => server.commit(false),
            }
        }
    }

    #[test]
    fn the_sheet_reopen_after_a_park_never_rides_the_unmap_reset_defaults() {
        // L32 live crash: toggle «Gato bongo» (a plain live redraw),
        // close the framed desktop's settings sheet (park), reopen —
        // the shell died on niri with "width 0 requested without
        // setting left and right anchors". Mechanism: the park's unmap
        // makes the compositor RESET the sheet's pending layer state to
        // the defaults; the reopen's first commit must ride a
        // re-asserted valid state, never those defaults. The toggle is
        // incidental — ANY close→reopen cycle does this — so the
        // sequence below drives the whole story through the real wire
        // order (`settings_sheet_requests`) without any toggle-specific
        // state.
        let wanted = (360u32, 644u32);
        let mut server = LayerServerModel::default();

        // Open #1 (fresh surface: not parked, nothing configured).
        replay_sheet_open(&mut server, &settings_sheet_requests(false, None, wanted));
        assert_eq!(server.protocol_error, None, "the first open commits a valid state");
        // The configure answers, the draw maps the sheet (buffered commit).
        server.commit(true);
        assert_eq!(server.protocol_error, None);

        // The «Gato bongo» toggle: a live redraw at the same size.
        server.commit(true);
        assert_eq!(server.protocol_error, None, "a live redraw commits nothing suspicious");

        // Close: park 1x1 + null-buffer unmap (close_desktop_settings),
        // then the compositor resets the pending state.
        server.set_size(1, 1);
        server.commit(false);
        assert_eq!(server.protocol_error, None);
        assert!(!server.mapped, "the park unmaps the sheet");
        assert_eq!(
            (server.width, server.height, server.anchor_top),
            (0, 0, false),
            "the unmap reset the compositor-side pending state to the defaults"
        );

        // Reopen: parked=true, configured=None — the commit sequence
        // that killed the live session.
        replay_sheet_open(&mut server, &settings_sheet_requests(true, None, wanted));
        assert_eq!(
            server.protocol_error,
            None,
            "the reopen must re-assert a valid state before its first commit"
        );
        assert_eq!(
            (server.width, server.height),
            wanted,
            "the reopen still lands the real size"
        );
    }

    #[test]
    fn the_rearmed_sheet_never_loses_its_layer() {
        // S22: «ahora el panel se abre detas de cada ventana». The
        // unmap reset drops the sheet's PENDING LAYER too (smithay @
        // ff5fa7d writes `Default::default()`, and Layer's default is
        // Background), so a reopen that re-asserts only the geometry
        // remaps the sheet at Background — UNDER the windows. The
        // re-arm must ride a set_layer back to the sheet's creation
        // layer, exactly like its anchor and margins.
        let wanted = (360u32, 644u32);
        let mut server = LayerServerModel::default();

        // Open #1 (fresh surface), then the draw maps it.
        replay_sheet_open(&mut server, &settings_sheet_requests(false, None, wanted));
        server.commit(true);
        assert_eq!(server.protocol_error, None);
        assert_eq!(
            server.pending_layer,
            Layer::Top,
            "a fresh sheet maps at its creation layer"
        );

        // Close: the park's null commit unmaps, and the compositor
        // resets the pending state — the layer included.
        server.set_size(1, 1);
        server.commit(false);
        assert_eq!(server.pending_layer, Layer::Background, "the unmap reset drops the layer");

        // Reopen: with no set_layer in the re-assert, the sheet remaps
        // at Background. The assertion below is the tripwire: a lost
        // layer fails here, not on the user's screen.
        replay_sheet_open(&mut server, &settings_sheet_requests(true, None, wanted));
        assert_eq!(
            server.pending_layer,
            Layer::Top,
            "the reopen must re-assert the creation layer — a sheet remapping at Background opens under the windows (S22)"
        );
    }

    #[test]
    fn a_fresh_sheet_open_never_depends_on_stale_surface_state() {
        // The first open ever (and a rebind's fresh surface) commits
        // anchor + size before its first commit: a brand-new surface's
        // defaults are the same 0x0/no-anchor state an unmap leaves.
        let wanted = (360u32, 588u32);
        let mut server = LayerServerModel::default();
        replay_sheet_open(&mut server, &settings_sheet_requests(false, None, wanted));
        assert_eq!(server.protocol_error, None);
        assert_eq!((server.width, server.height), wanted);
        assert!(server.anchor_top, "the sheet rides its top anchor");
    }

    #[test]
    fn a_live_same_size_sheet_open_commits_nothing() {
        // Gear pressed while the panel is open at the wanted size: the
        // plan re-asserts state and commits nothing.
        let wanted = (360u32, 644u32);
        let mut server = LayerServerModel::default();
        server.set_anchor_top();
        server.set_size(wanted.0, wanted.1);
        server.commit(true);
        replay_sheet_open(&mut server, &settings_sheet_requests(false, Some(wanted), wanted));
        assert_eq!(server.protocol_error, None);
        assert!(server.mapped, "no commit, so the sheet stays mapped");
    }

    #[test]
    fn the_settings_sheet_rebinds_when_the_pressed_output_differs() {
        // Verifier S3 #9: the closed sheet kept its output-bound layer, so
        // opening from another monitor reused the wrong surface. The
        // decision: bind on first use, keep the bound output, rebind on a
        // different one.
        assert!(settings_layer_needs_rebind(None, Some("DP-2")), "first bind");
        assert!(!settings_layer_needs_rebind(Some("DP-2"), Some("DP-2")), "same output stays");
        assert!(
            settings_layer_needs_rebind(Some("DP-2"), Some("HDMI-A-1")),
            "another monitor must rebind"
        );
        // An unnamed output (pre-enter) differs from a named bound one.
        assert!(settings_layer_needs_rebind(Some("DP-2"), None));
        assert!(!settings_layer_needs_rebind(None, None), "unnamed stays while unnamed");
    }

    #[test]
    fn the_desktop_panel_host_rebases_after_a_frame_removal() {
        // Verifier S3 #10: removing the frame that hosts the desktop panel
        // must close it, and later frames shift the host index down — the
        // same positional rule as the audio panel's host.
        assert_eq!(settings_host_after_frame_removal(None, 0), None);
        assert_eq!(
            settings_host_after_frame_removal(Some(2), 0),
            Some(1),
            "a lower-index removal shifts the host down"
        );
        assert_eq!(
            settings_host_after_frame_removal(Some(1), 1),
            None,
            "the host's own removal closes the panel"
        );
        assert_eq!(
            settings_host_after_frame_removal(Some(0), 1),
            Some(0),
            "a removal after the host is irrelevant"
        );
    }

    #[test]
    fn the_classic_panel_host_reindexes_or_closes_on_bar_removal() {
        // Verifier S3 #11: a lower-index monitor removal used to clamp the
        // host index and drop the panel state WITHOUT re-asserting the
        // surviving bar's geometry — an enlarged input surface left over
        // apps. The host follows its bar (the audio panel's rule); the
        // host's own removal closes the panel and its enlarged surface
        // dies with that bar.
        assert_eq!(settings_host_after_removal(None, 0), None);
        assert_eq!(
            settings_host_after_removal(Some(1), 0),
            Some(0),
            "the last bar keeps hosting across a lower-index removal"
        );
        assert_eq!(settings_host_after_removal(Some(1), 1), None, "own host removed");
        assert_eq!(settings_host_after_removal(Some(0), 1), Some(0));
    }

    #[test]
    fn a_rejected_reload_keeps_the_running_config() {
        // The reload path only yields a config when the whole candidate
        // resolves; on error the caller keeps what it had.
        assert!(watch::try_reload("[tokens]\nbg = ", eval_bar_config).is_err());
        let config =
            watch::try_reload("[tokens]\nbg = \"#000000\"\n", eval_bar_config).expect("reload");
        let ctx = config.document.eval_context().expect("tokens resolve");
        assert_eq!(
            ctx.token("bg"),
            Some(&config::Value::Color(config::Color::rgb(0, 0, 0)))
        );
    }

    #[test]
    fn banner_waits_for_its_initial_configure_before_drawing() {
        let mut banner = BannerConfigure::default();
        assert_eq!(
            banner.show((200, 60)),
            BannerConfigureAction::Reconfigure,
            "a fresh surface must request a configure"
        );
        assert_eq!(
            banner.configure((200, 60)),
            BannerConfigureAction::Draw,
            "the acked configure releases the buffer"
        );
        assert_eq!(
            banner.show((200, 60)),
            BannerConfigureAction::Draw,
            "a mapped, same-size replacement redraws directly"
        );
    }

    #[test]
    fn hiding_the_banner_forgets_the_acked_configure() {
        let mut banner = BannerConfigure::default();
        banner.show((200, 60));
        banner.configure((200, 60));
        banner.hide();
        assert_eq!(
            banner.show((200, 60)),
            BannerConfigureAction::Reconfigure,
            "after an unmap the same size still needs a new configure"
        );
    }

    #[test]
    fn hiding_a_never_shown_banner_commits_nothing() {
        // The surface holds (0,0) against a top-right anchor: committing it
        // would be a layer-shell protocol error.
        let banner = BannerConfigure::default();
        assert_eq!(banner.hide_commit(), None);
    }

    #[test]
    fn hiding_a_shown_banner_unmaps_at_its_size_once() {
        let mut banner = BannerConfigure::default();
        banner.show((200, 60));
        assert_eq!(banner.hide_commit(), Some((200, 60)), "the request was already sent");
        banner.configure((200, 60));
        assert_eq!(banner.hide_commit(), Some((200, 60)));
        banner.hide();
        assert_eq!(banner.hide_commit(), None, "a second hide commits nothing");
    }

    #[test]
    fn a_configure_in_flight_when_hiding_is_ignored() {
        let mut banner = BannerConfigure::default();
        banner.show((200, 60));
        banner.hide();
        assert_eq!(
            banner.configure((200, 60)),
            BannerConfigureAction::Ignore,
            "the hidden surface must not look configured"
        );
        assert_eq!(
            banner.show((200, 60)),
            BannerConfigureAction::Reconfigure,
            "the next show negotiates from scratch"
        );
    }

    #[test]
    fn only_the_latest_requested_configure_draws() {
        let mut banner = BannerConfigure::default();
        assert_eq!(banner.show((200, 60)), BannerConfigureAction::Reconfigure);
        assert_eq!(banner.show((240, 80)), BannerConfigureAction::Reconfigure);
        assert_eq!(
            banner.configure((200, 60)),
            BannerConfigureAction::Ignore,
            "the stale configure is not drawn at the old size"
        );
        assert_eq!(banner.configure((240, 80)), BannerConfigureAction::Draw);
    }

    #[test]
    fn stream_lost_marks_the_mic_unknown_until_the_next_snapshot() {
        let mut stale = false;
        // A lost stream flips the mic to unknown (R1-1)...
        assert!(mic_stale_transition(
            &mut stale,
            &audio::AudioEvent::StreamLost("pactl died".into())
        ));
        assert!(stale);
        // ...stays unknown across an unrelated write failure...
        assert!(!mic_stale_transition(
            &mut stale,
            &audio::AudioEvent::WriteFailed {
                device: audio::Device::Mic,
                reason: "wpctl failed".into(),
            }
        ));
        assert!(stale);
        // ...and the next fresh snapshot restores current truth.
        assert!(mic_stale_transition(
            &mut stale,
            &audio::AudioEvent::State(audio::AudioState::default())
        ));
        assert!(!stale);
        // Idempotent: no change when already in the target state.
        assert!(!mic_stale_transition(
            &mut stale,
            &audio::AudioEvent::State(audio::AudioState::default())
        ));
    }

    #[test]
    fn write_failed_becomes_a_brief_panel_status_line() {
        let line = audio_write_status(audio::Device::Output, "wpctl exited 1");
        assert!(line.contains("salida"));
        assert!(line.contains("wpctl exited 1"));
        let line = audio_write_status(audio::Device::Mic, "timed out after 5s");
        assert!(line.contains("micrófono"));
        assert!(line.contains("timed out after 5s"));
    }

    #[test]
    fn feed_spawn_failure_degrades_to_unavailable() {
        // R4-002: no expect — the snapshot shows both devices explicitly
        // unavailable, so the indicators dim instead of the bar dying.
        let state = audio_feed_spawn_failure_state();
        assert!(!state.output.available);
        assert!(!state.mic.available);
        assert!(state.output.reason.is_some());
        assert!(state.mic.reason.is_some());
    }

    #[test]
    fn a_snapshot_that_kills_the_output_cancels_a_pending_drag() {
        let available = audio::DeviceState {
            volume: Some(0.5),
            available: true,
            ..Default::default()
        };
        let gone = audio::DeviceState {
            reason: Some("PipeWire down".into()),
            ..Default::default()
        };

        // Mid-drag, output still available: the release commits the value.
        assert_eq!(audio_drag_commit(Some(0.4), &available), Some(0.4));
        // No drag in flight: nothing to commit, nothing to cancel.
        assert_eq!(audio_drag_commit(None, &available), None);

        // THE VERIFIER SEQUENCE, deterministic: a drag is in flight, a
        // snapshot arrives mid-drag and the output is unavailable — the
        // pending drag cancels, and the release that follows must not
        // turn the stale value into a SetVolume command.
        assert_eq!(
            audio_drag_commit(Some(0.4), &gone),
            None,
            "an unavailable output must not receive the pending volume"
        );
        // The event arm feeds the pending drag through the same guard: a
        // killing snapshot empties it, so the model holds no fiction for
        // the next frame and a later release has nothing to commit.
        assert_eq!(
            audio_drag_commit(audio_drag_commit(Some(0.4), &gone), &available),
            None
        );
    }

    #[test]
    fn audio_panel_host_follows_or_dies_with_bar_removal() {
        // Verifier blocker: host removal BEFORE the audio bar. Bar indices
        // are positions, not identities — the surviving host shifts down
        // with its surface and the panel follows it.
        assert_eq!(audio_panel_host_after_removal(Some(2), 0), Some(1));
        assert_eq!(audio_panel_host_after_removal(Some(1), 0), Some(0));
        // The host itself is removed: the panel dies with it.
        assert_eq!(audio_panel_host_after_removal(Some(1), 1), None);
        assert_eq!(audio_panel_host_after_removal(Some(0), 0), None);
        // Removal after the host leaves it untouched.
        assert_eq!(audio_panel_host_after_removal(Some(1), 2), Some(1));
        // No panel open: nothing to recompute.
        assert_eq!(audio_panel_host_after_removal(None, 0), None);
    }

    #[test]
    fn a_reload_with_the_panel_open_grows_only_the_host_bar() {
        // Verifier final block, deterministic multi-bar: two bars, the
        // audio panel open on the SECOND one, a reload changing the strip
        // height 40 → 48. The reload computes heights PER BAR: the host
        // carries the grown canvas, the other bar keeps its normal height.
        let is_host = |idx: usize| idx == 1;
        let target = |idx: usize| {
            bar_target(
                false, false, false, false, true,
                is_host(idx),
                false, 0, 48,
            )
        };
        assert_eq!(
            target(1),
            (render::audio_panel_surface_height(48), 48),
            "the host grows to strip + panel"
        );
        assert_eq!(
            target(0),
            (48, 48),
            "a non-host bar must keep its normal height on reload"
        );

        // Then close: ONLY the host's target changes back; the untouched
        // bar was never grown, so close restores exactly the host and
        // nothing is stranded at the grown size. (The old one-height-
        // for-all-bars reload loop grew both bars here and close restored
        // only the host — the other stayed at the panel height forever.)
        let after_close = |idx: usize| {
            bar_target(
                false, false, false, false, false,
                is_host(idx),
                false, 0, 48,
            )
        };
        assert_eq!(after_close(1), (48, 48), "close restores exactly the host");
        assert_eq!(after_close(0), target(0), "the other bar never moved");
    }

    #[test]
    fn a_strip_reload_commits_the_exclusive_even_when_the_height_is_fixed() {
        // Verifier final block: the settings canvas is strip-INDEPENDENT
        // (fixed height), so a strip reload 40 → 48 with the panel open
        // leaves the height target unchanged while the exclusive zone goes
        // stale — exactly the case a height-only early return skipped (the
        // bar kept claiming 40px of strip against a 48px strip).
        let fixed = render::settings_surface_height(0);
        assert_eq!(
            bar_target(true, true, false, false, false, false, false, 0, 40).0,
            fixed,
            "the settings height target is strip-independent"
        );
        assert!(
            RequestedGeometry::new(fixed, 40).needs_commit(bar_target(
                true, true, false, false, false, false, false, 0, 48
            )),
            "unchanged height with a stale exclusive zone must commit"
        );
        // Fully unchanged geometry (height and zone): no commit.
        assert!(!RequestedGeometry::new(fixed, 40).needs_commit(bar_target(
            true, true, false, false, false, false, false, 0, 40
        )));
        // The popout canvas is likewise fixed; the same rule holds.
        assert!(RequestedGeometry::new(render::BAR_HEIGHT_POPUP, 40).needs_commit(bar_target(
            false, false, true, true, false, false, false, 0, 48
        )));
        // A height-only difference still commits.
        assert!(RequestedGeometry::new(fixed, 48).needs_commit((fixed + 8, 48)));
        // Close keeps height AND exclusive consistent with the strip: the
        // closed target carries both, so a close can never strand a stale
        // zone the reload's skipped commit left behind.
        assert_eq!(
            bar_target(false, false, false, false, false, false, false, 0, 48),
            (48, 48)
        );
    }

    #[test]
    fn an_open_close_before_the_configure_still_restores() {
        // R3-2: open → close inside one round-trip — the compositor
        // delivers its configure only after the close, so the configured
        // height never moves off the normal size while an enlargement
        // request is outstanding. The decision must read the REQUESTED
        // geometry so every close still commits the restore (the old
        // configured-height comparison saw an equal target, skipped, and
        // stranded the enlargement after close). All four close paths
        // (settings, popout, audio panel, center) land through
        // sync_bar_geometry, so the shared decision carries the
        // deterministic evidence for each open height below.
        let normal = bar_target(false, false, false, false, false, false, false, 0, 48);
        let opens = [
            render::settings_surface_height(0),
            render::BAR_HEIGHT_POPUP,
            render::audio_panel_surface_height(48),
            render::center_surface_height(0),
        ];
        for open_height in opens {
            assert_ne!(open_height, 48, "an open must actually enlarge");
            let mut requested = RequestedGeometry::new(48, 48);
            // The open commits; its configure is NOT delivered.
            requested.record_height(open_height);
            assert!(
                requested.needs_commit(normal),
                "a close must commit while an enlargement request is outstanding"
            );
            // Once the close lands, an equal target keeps skipping: the
            // reload-path semantics are untouched.
            requested.record(normal.0, normal.1);
            assert!(!requested.needs_commit(normal));
        }
    }
}

/// F10 T3: integrated validation — the whole audio pipeline state with
/// fakes only: AudioEvent → Shell decision layer → BarModel → layout
/// rects → panel layout/hit → drawn surface. No backend thread runs, no
/// real audio is touched, no Wayland objects exist. Shell itself is not
/// constructible under test, so [`AudioView`] mirrors the Shell's audio
/// F15 T10 S5 instrumentation: a counting allocator, active only in the
/// test binary, that lets allocation-reuse tests read how many bytes a
/// frame actually allocates (cold vs warm). Transparent pass-through to
/// the system allocator; production builds never compile it.
#[cfg(test)]
pub mod perf_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
    static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

    struct Counting;

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    /// One reading of the counters.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Reading {
        pub count: usize,
        pub bytes: usize,
    }

    pub fn snapshot() -> Reading {
        Reading {
            count: ALLOC_COUNT.load(Ordering::Relaxed),
            bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        }
    }

    /// Allocations between two readings (what a code block allocated).
    pub fn delta(start: Reading, end: Reading) -> Reading {
        Reading { count: end.count - start.count, bytes: end.bytes - start.bytes }
    }
}

/// fields line-by-line against the exact pure functions its methods call
/// (`audio_event_is_current`, `mic_stale_transition`, `audio_drag_commit`,
/// `audio_write_status`); presentation (drawing) stays a separate,
/// test-controlled step, which is what makes the frame-pending ordering
/// (R3-3) expressible. Every test documents CURRENT behavior — the
/// recorded follow-ups R3-3 and R3-4 are pinned as-is, not fixed here.
#[cfg(test)]
mod audio_pipeline {
    use super::*;

    /// Both devices live: output 75%, mic 60%, unmuted.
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

    /// The Shell's audio state, mirrored field-for-field from
    /// `handle_audio_event`, `open_audio_panel` and the disable arm of
    /// `sync_audio_backend`. `commands` is the fake command channel:
    /// every send the mirrored arms make lands here instead of a backend.
    struct AudioView {
        generation: u64,
        state: audio::AudioState,
        mic_stale: bool,
        status: Option<String>,
        drag: Option<f64>,
        panel_open: bool,
        commands: Vec<audio::AudioCommand>,
    }

    impl AudioView {
        /// Backend enabled at generation 1, panel closed, backend idle.
        fn enabled() -> Self {
            Self {
                generation: 1,
                state: audio::AudioState::default(),
                mic_stale: false,
                status: None,
                drag: None,
                panel_open: false,
                commands: Vec::new(),
            }
        }

        /// Mirrors `handle_audio_event`'s decision layer arm by arm,
        /// minus the draw tail (presentation is the tests' step).
        fn handle(&mut self, generation: u64, event: audio::AudioEvent) {
            if !audio_event_is_current(generation, self.generation) {
                return;
            }
            mic_stale_transition(&mut self.mic_stale, &event);
            match event {
                audio::AudioEvent::State(state) => {
                    self.status = None;
                    self.state = state;
                    self.drag = audio_drag_commit(self.drag, &self.state.output);
                }
                audio::AudioEvent::StreamLost(_) => {}
                // T2 S3: settlements belong to the drag machine — the
                // mirror pins only the transient-mark layer here.
                audio::AudioEvent::VolumeSettled { .. } => {}
                audio::AudioEvent::WriteFailed { device, reason } => {
                    self.status = Some(audio_write_status(device, &reason));
                }
            }
        }

        /// Mirrors `open_audio_panel`: transients clear, the panel opens,
        /// and exactly one Refresh is sent (the on-demand load, S3).
        fn open_panel(&mut self) {
            self.panel_open = true;
            self.drag = None;
            self.status = None;
            self.commands.push(audio::AudioCommand::Refresh);
        }

        /// Mirrors `sync_audio_backend`'s (false, true) arm: the
        /// generation dies, state and transients reset — and the panel is
        /// NOT closed (R3-4 current behavior, pinned here).
        fn disable(&mut self) {
            self.generation += 1;
            self.state = audio::AudioState::default();
            self.mic_stale = false;
            self.status = None;
            self.drag = None;
        }

        /// Mirrors `view()`'s audio fields onto the BarModel.
        fn view(&self) -> render::BarModel {
            render::BarModel {
            system: None,
                workspaces: Vec::new(),
                focused_app: String::new(),
                focused_app_title: String::new(),
                focused_app_icon: None,
                today: None,
                notif_unseen: 0,
                notif_center: None,
                time_text: "10:30".into(),
                date_text: String::new(),
                popup_open: false,
                brightness: 100.0,
                hover_hora: false,
                hover_button: None,
                tray: Vec::new(),
                audio: self.state.clone(),
                media: Vec::new(),
                media_art: None,
                spectrum: None,
                audio_mic_stale: self.mic_stale,
                audio_panel: self.panel_open.then(|| render::AudioPanelModel {
                    slider_drag: self.drag,
                    status: self.status.clone(),
                    media_status: None,
                    media: None,
                }),
                output_bars: Vec::new(),
                settings: None,
                ..Default::default()
            }
        }
    }

    /// Draws through the production path at scale 1: the same `draw_bar`
    /// every bar frame uses, layout included.
    fn draw(model: &render::BarModel, w: u32, h: u32) -> (tiny_skia::Pixmap, render::BarLayout) {
        let mut engine = render::TextEngine::new();
        let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("pixmap");
        let layout =
            render::draw_bar(&mut pixmap, &mut engine, model, &render::BarConfig::default(), 1.0);
        (pixmap, layout)
    }

    /// Non-background ink inside a rect (any alpha): glyph or text drawn.
    fn ink(pixmap: &tiny_skia::Pixmap, rect: render::Rect, bg: [u8; 3]) -> usize {
        let (rx, ry, rw, rh) = rect;
        (rx as u32..(rx + rw) as u32)
            .filter(|x| {
                (ry as u32..(ry + rh) as u32).any(|y| {
                    pixmap
                        .pixel(*x, y)
                        .is_some_and(|p| p.alpha() > 0 && [p.red(), p.green(), p.blue()] != bg)
                })
            })
            .count()
    }

    /// Pixels at the theme fg's FULL RGBA: lit ink. Dimmed draws keep the
    /// fg's RGB but drop alpha, so this count separates lit from dimmed.
    fn lit(pixmap: &tiny_skia::Pixmap, rect: render::Rect, fg: theme::Rgba) -> usize {
        let (rx, ry, rw, rh) = rect;
        (rx as u32..(rx + rw) as u32)
            .filter(|x| {
                (ry as u32..(ry + rh) as u32).any(|y| {
                    pixmap
                        .pixel(*x, y)
                        .is_some_and(|p| {
                            [p.red(), p.green(), p.blue(), p.alpha()] == [fg.r, fg.g, fg.b, fg.a]
                        })
                })
            })
            .count()
    }

    fn theme() -> theme::Theme {
        render::BarConfig::default().theme
    }

    // --- S4: two indicators, always visible, live with the panel closed ---

    #[test]
    fn s4_a_snapshot_reaches_both_chips_while_the_panel_stays_closed() {
        let mut view = AudioView::enabled();
        // One State pulse (a burst's single coalesced snapshot) applies...
        view.handle(1, audio::AudioEvent::State(live()));
        let model = view.view();
        // ...and the panel stays closed: the subscription feeds the chips
        // alone (S4's "active subscription while the panel is closed").
        assert!(model.audio_panel.is_none());

        // The chips land on the strip in device order and draw lit.
        let (pixmap, layout) = draw(&model, 400, 40);
        assert_eq!(layout.audio.len(), 2);
        assert_eq!(layout.audio[0].1, audio::Device::Output);
        assert_eq!(layout.audio[1].1, audio::Device::Mic);
        assert!(layout.audio_panel.is_none());
        let fg = theme().fg;
        assert!(lit(&pixmap, layout.audio[0].0, fg) > 0, "speaker lit");
        assert!(lit(&pixmap, layout.audio[1].0, fg) > 0, "mic lit");

        // A straggler from an earlier generation carries DIFFERENT state:
        // the gate drops it, the view model keeps current truth.
        let mut stale = live();
        stale.output.muted = true;
        stale.output.volume = Some(0.0);
        view.handle(0, audio::AudioEvent::State(stale));
        assert_eq!(view.state.output.volume, Some(0.75), "stale event never applies");
        assert!(!view.state.output.muted);
    }

    #[test]
    fn s4_a_lost_stream_dims_only_the_mic_through_the_full_chain() {
        let mut view = AudioView::enabled();
        view.handle(1, audio::AudioEvent::State(live()));
        // StreamLost flips the mic-stale mark (R1-1) and nothing else...
        view.handle(1, audio::AudioEvent::StreamLost("pactl died".into()));
        assert!(view.mic_stale);
        // ...the BarModel carries the mark...
        assert!(view.view().audio_mic_stale);
        // ...and the drawn strip dims exactly the mic chip.
        let (pixmap, layout) = draw(&view.view(), 400, 40);
        let fg = theme().fg;
        assert!(lit(&pixmap, layout.audio[0].0, fg) > 0, "output stays lit");
        assert_eq!(
            lit(&pixmap, layout.audio[1].0, fg),
            0,
            "the stale mic draws dimmed, never fg"
        );
        // The shape survives (unknown glyph); only the contrast is gone.
        let bg = theme().bg;
        assert!(ink(&pixmap, layout.audio[1].0, [bg.r, bg.g, bg.b]) > 0);
    }

    // --- S1: one integrated quick-controls panel ---

    #[test]
    fn s1_the_panel_opens_on_demand_and_lays_out_inside_the_grown_canvas() {
        let mut view = AudioView::enabled();
        view.handle(1, audio::AudioEvent::State(live()));
        view.open_panel();
        // Opening loads on demand: exactly one Refresh, nothing else (S3).
        assert_eq!(view.commands, vec![audio::AudioCommand::Refresh]);

        // The model maps, with no stale transients greeting the open.
        let model = view.view();
        assert_eq!(
            model.audio_panel,
            Some(render::AudioPanelModel { slider_drag: None, status: None, media_status: None, media: None })
        );

        // Layout: the panel starts at the strip height, fills the grown
        // canvas below it, and centers on the bar.
        let surface = render::audio_panel_surface_height(40);
        let (pixmap, layout) = draw(&model, 400, surface);
        let panel = layout.audio_panel.expect("open panel gets a layout");
        assert_eq!(panel.rect.1, 40.0);
        assert_eq!(panel.rect.3 as u32 + 40, surface, "surface = strip + panel");
        assert!((panel.rect.0 - (400.0 - panel.rect.2) / 2.0).abs() < 1e-4);

        // The chips are still on the strip (S4: always visible).
        assert_eq!(layout.audio.len(), 2);

        // Hits: slider band, both mute rows (switch end included), dead zones.
        let (gx, gy, gw, gh) = panel.groove;
        assert_eq!(
            render::audio_panel_hit(&panel, gx + gw / 2.0, gy + gh / 2.0),
            render::AudioPanelHit::Slider
        );
        let (ox, oy, ow, _) = panel.mute_output;
        assert_eq!(
            render::audio_panel_hit(&panel, ox + ow - 6.0, oy + 4.0),
            render::AudioPanelHit::MuteOutput,
            "the switch end still targets the row"
        );
        let (mx, my, mw, _) = panel.mute_mic;
        assert_eq!(
            render::audio_panel_hit(&panel, mx + mw / 2.0, my + 4.0),
            render::AudioPanelHit::MuteMic
        );
        assert_eq!(
            render::audio_panel_hit(&panel, 5.0, 5.0),
            render::AudioPanelHit::None,
            "the strip above the panel is not panel content"
        );
        assert_eq!(
            render::audio_panel_hit(&panel, 399.0, panel.rect.1 + 1.0),
            render::AudioPanelHit::None,
            "outside the panel is a dead zone"
        );

        // And the panel actually draws inside the grown surface.
        let bg = theme().bg;
        assert!(ink(&pixmap, panel.rect, [bg.r, bg.g, bg.b]) > 0);
    }

    // --- S2: volume and mute control, WriteFailed presentation (R3-3) ---

    #[test]
    fn s2_a_slider_drag_commits_one_command_and_the_failure_line_orders_as_presented() {
        let mut view = AudioView::enabled();
        view.handle(1, audio::AudioEvent::State(live()));
        view.open_panel();
        let (_, layout) = draw(&view.view(), 400, render::audio_panel_surface_height(40));
        let panel = layout.audio_panel.expect("panel");

        // Press on the slider band: the pointer's fraction is UI-local truth.
        let (gx, gy, gw, _) = panel.groove;
        let px = gx + gw * 0.25;
        assert_eq!(
            render::audio_panel_hit(&panel, px, panel.groove.1),
            render::AudioPanelHit::Slider
        );
        let drag = render::audio_slider_fraction(px, panel.groove);
        assert!((drag - 0.25).abs() < 1e-4);
        view.drag = Some(drag); // the drawn volume follows the pointer

        // Release: exactly ONE command — the pending value. One gesture,
        // one spawn; the debounce lives at the panel's edge.
        let committed = audio_drag_commit(view.drag, &view.state.output);
        assert_eq!(committed, Some(drag), "an available output commits the value");
        view.commands.push(audio::AudioCommand::SetVolume(
            audio::Device::Output,
            committed.expect("available output commits"),
        ));
        assert_eq!(
            view.commands,
            vec![
                audio::AudioCommand::Refresh,
                audio::AudioCommand::SetVolume(audio::Device::Output, 0.25)
            ]
        );

        // The write fails: the line presents in the reserved status row...
        view.handle(
            1,
            audio::AudioEvent::WriteFailed {
                device: audio::Device::Output,
                reason: "wpctl exited 1".into(),
            },
        );
        assert!(view.status.as_deref().is_some_and(|s| s.contains("wpctl exited 1")));
        let bg = theme().bg;
        let (pixmap, layout) = draw(&view.view(), 400, render::audio_panel_surface_height(40));
        assert!(
            ink(&pixmap, layout.audio_panel.expect("panel").status, [bg.r, bg.g, bg.b]) > 0,
            "the failure line is presented"
        );

        // ...and the forced resync snapshot the backend emits clears it.
        view.handle(1, audio::AudioEvent::State(live()));
        assert_eq!(view.status, None);

        // CURRENT BEHAVIOR (R3-3 follow-up, pinned not fixed): on a
        // pending frame — the failure and its resync both consumed before
        // the next presented draw — the line is cleared BEFORE
        // presentation and never shows.
        let mut pending = AudioView::enabled();
        pending.handle(1, audio::AudioEvent::State(live()));
        pending.open_panel();
        pending.handle(
            1,
            audio::AudioEvent::WriteFailed {
                device: audio::Device::Output,
                reason: "wpctl exited 1".into(),
            },
        );
        pending.handle(1, audio::AudioEvent::State(live())); // forced resync
        assert!(pending.status.is_none(), "the resync already cleared the line");
        let (pixmap, layout) = draw(&pending.view(), 400, render::audio_panel_surface_height(40));
        assert_eq!(
            ink(&pixmap, layout.audio_panel.expect("panel").status, [bg.r, bg.g, bg.b]),
            0,
            "cleared before presentation (R3-3, current behavior)"
        );
    }

    #[test]
    fn s2_mute_rows_route_by_device_and_disabled_controls_consume_presses() {
        let mut view = AudioView::enabled();
        view.handle(1, audio::AudioEvent::State(live()));
        view.open_panel();
        let (_, layout) = draw(&view.view(), 400, render::audio_panel_surface_height(40));
        let panel = layout.audio_panel.expect("panel");

        // Whole-row targets route to their devices.
        let (ox, oy, ow, oh) = panel.mute_output;
        let (mx, my, mw, mh) = panel.mute_mic;
        assert_eq!(
            render::audio_panel_hit(&panel, ox + ow / 2.0, oy + oh / 2.0),
            render::AudioPanelHit::MuteOutput
        );
        assert_eq!(
            render::audio_panel_hit(&panel, mx + mw / 2.0, my + mh / 2.0),
            render::AudioPanelHit::MuteMic
        );
        view.commands.push(audio::AudioCommand::ToggleMute(audio::Device::Output));
        view.commands.push(audio::AudioCommand::ToggleMute(audio::Device::Mic));
        assert_eq!(
            view.commands[1..],
            [
                audio::AudioCommand::ToggleMute(audio::Device::Output),
                audio::AudioCommand::ToggleMute(audio::Device::Mic)
            ]
        );

        // The output dies mid-gesture: the snapshot cancels the pending drag...
        view.drag = Some(0.4);
        let mut gone = live();
        gone.output = audio::DeviceState::default();
        view.handle(1, audio::AudioEvent::State(gone));
        assert_eq!(view.drag, None, "a killing snapshot cancels the drag");
        // ...the press still lands (consumed) but can never become a write.
        assert_eq!(
            render::audio_panel_hit(&panel, panel.groove.0 + 4.0, panel.groove.1),
            render::AudioPanelHit::Slider,
            "the press is consumed"
        );
        assert_eq!(
            audio_drag_commit(Some(0.4), &view.state.output),
            None,
            "never a retry"
        );
        // The drawn control is disabled, not invented: no value at all.
        assert_eq!(
            render::slider_display(view.state.output.available, view.state.output.volume, None),
            (false, None)
        );
    }

    // --- S3: reactive, no polling, resources on demand ---

    #[test]
    fn s3_the_pipeline_moves_only_on_events_and_loads_on_demand() {
        let mut view = AudioView::enabled();
        // Backend on, panel closed, no events: nothing is ever sent on a
        // timer — the chips ride pulses alone.
        assert!(view.commands.is_empty());
        assert_eq!(view.state, audio::AudioState::default());

        // Each open loads exactly once; opens are the only loads.
        view.open_panel();
        view.open_panel(); // in the real Shell a close happened in between
        assert_eq!(
            view.commands,
            vec![
                audio::AudioCommand::Refresh,
                audio::AudioCommand::Refresh
            ]
        );

        // Disable: the generation dies and stragglers land stale...
        let dead = view.generation;
        view.disable();
        view.handle(dead, audio::AudioEvent::State(live()));
        assert_eq!(view.state, audio::AudioState::default(), "straggler dropped");
        // ...and after a re-enable only the new generation applies.
        view.generation += 1;
        view.handle(view.generation, audio::AudioEvent::State(live()));
        assert_eq!(view.state, live());
    }

    // --- S5: default in new bars, opt-in for custom lists ---

    #[test]
    fn s5_the_default_composes_the_module_and_custom_lists_opt_in() {
        // The embedded default slots the module: the sync gate wants the
        // backend (the spawn arm), with no setup from the user. Its
        // visible half is every draw above — draw() uses the default
        // config and the chips appear.
        assert!(default_bar_config().document.uses_kind(config::ModuleKind::Audio));

        // A custom list without it opts OUT — the stop arm runs instead
        // and the bar's own layout is untouched.
        let without = eval_bar_config(
            "[module.tray]\ntype = \"tray\"\n\n[[slot]]\nmodules = [\"tray\"]\n",
        )
        .expect("valid config");
        assert!(!without.document.uses_kind(config::ModuleKind::Audio));

        // One declaration + one slot entry opts IN, neighbors unmoved.
        let with = eval_bar_config(
            "[module.tray]\ntype = \"tray\"\n[module.audio]\ntype = \"audio\"\n\
             [[slot]]\nmodules = [\"tray\", \"audio\"]\n",
        )
        .expect("valid config");
        assert!(with.document.uses_kind(config::ModuleKind::Audio));
    }

    // --- R3-4 (pinned current behavior): disable leaves the panel open ---

    #[test]
    fn r34_disabling_the_module_resets_the_data_but_leaves_the_panel_open() {
        // CURRENT BEHAVIOR (R3-4 follow-up, pinned not fixed): dropping
        // the audio module while the panel is open resets everything the
        // backend fed — and the panel itself stays open on the grown
        // surface, now rendering the reset (unavailable) state.
        let mut view = AudioView::enabled();
        view.handle(1, audio::AudioEvent::State(live()));
        view.open_panel();
        assert!(view.panel_open);

        view.disable(); // the sync gate's stop arm, mirrored
        assert_eq!(view.state, audio::AudioState::default(), "device truth resets");
        assert!(view.panel_open, "R3-4: the panel survives the disable");
        assert_eq!(view.status, None, "transients die with the backend");
        assert_eq!(view.drag, None);

        // The model still maps — disabled controls, no invented values.
        let model = view.view();
        assert_eq!(
            model.audio_panel,
            Some(render::AudioPanelModel { slider_drag: None, status: None, media_status: None, media: None })
        );
        assert_eq!(
            render::slider_display(model.audio.output.available, model.audio.output.volume, None),
            (false, None)
        );
        let (_, layout) = draw(&model, 400, render::audio_panel_surface_height(40));
        let panel = layout.audio_panel.expect("panel layout");
        // A press still lands (consumed); a release cannot become a write.
        let (gx, gy, gw, _) = panel.groove;
        assert_eq!(
            render::audio_panel_hit(&panel, gx + gw / 2.0, gy),
            render::AudioPanelHit::Slider
        );
        assert_eq!(audio_drag_commit(Some(0.9), &view.state.output), None);
        // In-flight snapshots of the dead generation cannot repopulate it.
        view.handle(1, audio::AudioEvent::State(live()));
        assert_eq!(view.state, audio::AudioState::default());
    }

    // --- T2 S3: drag-write behavior lives in the production `AudioDrag`
    // --- machine; it is tested directly in `audio_drag_machine` below.
}


/// T2 S3: the production [`AudioDrag`] write state machine, driven exactly
/// as the Shell drives it — pointer events in, backend events in, issued
/// commands collected by a sink that can also reject them (a closed
/// command channel). One implementation, no test mirror: whatever these
/// tests pin is the code the Shell runs.
#[cfg(test)]
mod audio_drag_machine {
    use super::*;

    /// An available output at `volume` (the normal snapshot).
    fn available(volume: f64) -> audio::DeviceState {
        audio::DeviceState {
            volume: Some(volume),
            muted: false,
            available: true,
            ..Default::default()
        }
    }

    fn gone() -> audio::DeviceState {
        audio::DeviceState::default()
    }

    fn drag_cmd(value: f64, tag: u64) -> audio::AudioCommand {
        audio::AudioCommand::DragVolume { device: audio::Device::Output, value, tag }
    }

    /// The harness: the production machine plus the send seam. The sink
    /// collects commands; `reject_next` simulates a closed command channel
    /// (the backend stopped) — the rejection is fed back exactly like
    /// `Shell::send_drag_write` does.
    #[derive(Default)]
    struct Rig {
        machine: AudioDrag,
        sent: Vec<audio::AudioCommand>,
        reject_next: bool,
    }

    impl Rig {
        fn issue(&mut self, command: Option<audio::AudioCommand>) {
            let Some(command) = command else { return };
            if self.reject_next {
                self.reject_next = false;
                self.machine.on_rejected();
                return;
            }
            self.sent.push(command);
        }

        fn move_to(&mut self, value: f64, now: Instant) {
            let command = self.machine.move_to(value, now);
            self.issue(command);
        }

        fn finish(&mut self, output: &audio::DeviceState) {
            let command = self.machine.finish(output);
            self.issue(command);
        }

        fn settled(&mut self, tag: u64, failed: bool) -> bool {
            let (command, released) = self.machine.on_settled(tag, failed);
            self.issue(command);
            released
        }
    }

    /// Coalescing happens at the source: against a backend that never
    /// settles, any number of moves cost exactly ONE write and one pending
    /// slot; the release joins that same slot; the settle dispatches the
    /// final. The command channel can never accumulate a drag queue,
    /// however slow `wpctl` is.
    #[test]
    fn t2_moves_coalesce_at_the_source_under_a_slow_backend() {
        let mut rig = Rig::default();
        let t0 = Instant::now();

        rig.machine.start_drag(0.25);
        rig.move_to(0.30, t0);
        assert_eq!(rig.sent, [drag_cmd(0.30, 1)]);

        // 50 moves against a stuck backend: still exactly one write.
        for i in 1..=50u32 {
            let value = 0.30 + f64::from(i) / 100.0;
            rig.move_to(value, t0 + Duration::from_millis(u64::from(i) * 5));
        }
        assert_eq!(rig.sent, [drag_cmd(0.30, 1)], "a slow backend cannot queue a drag");

        // Release while the write is in flight: the final WAITS in the one
        // pending slot (held for display), no second command yet.
        rig.finish(&available(0.80));
        assert_eq!(rig.sent.len(), 1);
        assert_eq!(rig.machine.display(), Some(0.80), "the held final outranks snapshots");

        // The in-flight write settles: the pending final goes out now.
        assert!(!rig.settled(1, false), "a live write's settle never releases the final hold");
        assert_eq!(rig.sent[1], drag_cmd(0.80, 2));

        // Its settlement releases the hold; the display falls to the (now
        // applied) snapshot.
        assert!(rig.settled(2, false));
        assert_eq!(rig.machine.display(), None);
    }

    /// The hold correlates by TAG, not value: an older live write with the
    /// same value settling late must not release the final's hold, a dead
    /// output cancels everything (S2), unknown tags change nothing, and a
    /// second end-of-drag event is a no-op.
    #[test]
    fn t2_hold_is_tag_correlated_and_stale_events_change_nothing() {
        let mut rig = Rig::default();
        let t0 = Instant::now();

        rig.machine.start_drag(0.50);
        rig.move_to(0.50, t0); // live write tag 1
        // Release at the SAME value the live write carries: the final gets
        // its own tag and waits behind the in-flight live write.
        rig.finish(&available(0.50));
        assert_eq!(rig.sent.len(), 1);
        assert_eq!(rig.machine.display(), Some(0.50));

        // The live write (value == final value, tag 1 != hold tag 2)
        // settles late: value-only matching would release the hold here.
        assert!(!rig.settled(1, false), "a same-value live settle must not clear the final hold");
        assert_eq!(rig.sent[1], drag_cmd(0.50, 2), "the repeated final is a distinct write");
        assert_eq!(rig.machine.display(), Some(0.50));

        // An available snapshot of the queued write (older truth, the
        // final not yet settled) does not move the display; the machine
        // only reacts when the output DIES. (A MUTE failure — WriteFailed
        // on the output — has no machine input at all: it can never clear
        // the hold, structurally.)
        assert!(!rig.machine.on_state(&available(0.50)));
        assert_eq!(rig.machine.display(), Some(0.50));

        // An UNKNOWN tag (nothing in flight) changes nothing at all.
        assert!(!rig.settled(99, false));
        assert!(rig.machine.display().is_some());

        // The final's own settlement releases the hold exactly once.
        assert!(rig.settled(2, false));
        assert_eq!(rig.machine.display(), None);
        // A trailing duplicate end-event finds no drag: no double commit.
        rig.finish(&available(0.50));
        assert_eq!(rig.sent.len(), 2);

        // A live write BEFORE the kill is ordinary; the kill snapshot then
        // cancels drag, hold and pending: the release afterwards can never
        // become a command (S2: never retry).
        rig.machine.start_drag(0.90);
        rig.move_to(0.90, t0 + Duration::from_secs(1));
        assert_eq!(rig.sent.len(), 3, "the pre-kill live write went out (tag 3)");
        assert!(rig.machine.on_state(&gone()), "the killing snapshot cancels the drag");
        assert_eq!(rig.machine.display(), None);
        rig.finish(&gone());
        assert_eq!(rig.sent.len(), 3, "no command for the dead gesture");
        // Its settlement carries a tag the machine already forgot (the
        // kill dropped the slot): ignored — nothing dispatches, nothing
        // releases.
        assert!(!rig.settled(3, false));
    }

    /// Failure recovery and channel rejection: a failed write frees the
    /// slot and the pending latest value retries; a rejected send (backend
    /// stopped) drops every transient state and latches until reset; tags
    /// keep counting across resets so a straggler settlement of a previous
    /// session can never collide with a new hold.
    #[test]
    fn t2_failure_retries_rejection_latches_and_tags_survive_resets() {
        let mut rig = Rig::default();
        let t0 = Instant::now();

        // A failed live write: the pending latest value retries as soon as
        // the slot frees (settle-driven, so it needs no pace gate).
        rig.machine.start_drag(0.50);
        rig.move_to(0.50, t0);
        rig.move_to(0.60, t0 + Duration::from_millis(150));
        assert_eq!(rig.sent.len(), 1, "the second move waits in the pending slot");
        assert!(!rig.settled(1, true), "a live write's failure never releases the final hold");
        assert_eq!(rig.sent[1], drag_cmd(0.60, 2), "the failure retries the latest value");

        // Rejection: the failure's retry dispatch lands on a backend that
        // just stopped (send rejected) — nothing will settle: the machine
        // drops its transient state and latches shut.
        rig.machine.start_drag(0.70);
        rig.move_to(0.70, t0 + Duration::from_secs(1)); // waits in the pending slot
        assert_eq!(rig.sent.len(), 2);
        rig.reject_next = true;
        assert!(!rig.settled(2, true), "a live write's failure never releases the final hold");
        assert_eq!(rig.machine.display(), None, "a rejected write leaves nothing held");
        rig.move_to(0.80, t0 + Duration::from_secs(2));
        rig.finish(&available(0.80));
        assert_eq!(rig.sent.len(), 2, "no further writes while latched");

        // Reset (a fresh backend via panel reopen / respawn): writes may
        // start over — and tags keep counting (4, not 1), so a straggler
        // settlement of the previous session can never collide.
        rig.machine.reset();
        rig.machine.start_drag(0.80);
        rig.move_to(0.80, t0 + Duration::from_secs(3));
        assert_eq!(rig.sent[2], drag_cmd(0.80, 4), "tags survive resets");
    }

    /// Pointer-driven writes stay pace-gated; settle-driven dispatch (the
    /// pending final / retry) bypasses the pace so the guaranteed final
    /// never waits for it.
    #[test]
    fn t2_pace_gates_pointer_moves_but_never_the_settled_final() {
        let mut rig = Rig::default();
        let t0 = Instant::now();

        rig.machine.start_drag(0.25);
        rig.move_to(0.30, t0); // tag 1
        // Inside the pace window, a free slot still waits.
        rig.move_to(0.40, t0 + Duration::from_millis(50));
        // Slot busy: the value waits as pending regardless of pace.
        rig.move_to(0.50, t0 + Duration::from_millis(60));
        assert_eq!(rig.sent, [drag_cmd(0.30, 1)]);

        // Release joins as the pending final; the live write's settle
        // dispatches it on the freed slot, and the final's OWN settle
        // releases the hold. Pace never delays the guaranteed final.
        rig.finish(&available(0.50));
        assert!(!rig.settled(1, false));
        assert_eq!(rig.sent[1], drag_cmd(0.50, 2));
        assert!(rig.settled(2, false));
    }

    /// F16 S14: the shared volume press starts the gesture, so a following
    /// burst of motion actually steers BOTH volume sliders (the OSD panel
    /// and the audio popout call this same function). The burst coalesces to
    /// one in-flight write while the preview always shows the latest pointer
    /// value, and the release hands the final value over exactly once.
    #[test]
    fn s14_the_shared_volume_press_makes_a_motion_burst_steer_and_release_once() {
        let mut machine = AudioDrag::new();
        let mut gesture = SliderGesture::new();
        let t0 = Instant::now();

        let (press, first) = volume_slider_press(&mut machine, &mut gesture, 0.20, t0);
        assert_eq!(press.value, 0.20);
        assert!(machine.dragging(), "the press starts the drag");
        assert_eq!(machine.display(), Some(0.20), "the knob is the pointer preview");
        assert_eq!(first, drag_cmd(0.20, 1));

        let mut writes = 1;
        let mut paints = 1; // the press paint
        for i in 1..=40u32 {
            let t = t0 + Duration::from_millis(u64::from(i) * 2);
            let value = 0.20 + f64::from(i) / 100.0;
            let (step, command) = volume_slider_motion(&mut machine, &mut gesture, value, t);
            assert_eq!(
                gesture.preview(),
                Some(step.value),
                "the preview is the latest pointer value, never an echo"
            );
            if command.is_some() {
                writes += 1;
            }
            if step.paint {
                paints += 1;
            }
        }
        assert_eq!(writes, 1, "one in-flight write: the burst cannot queue");
        assert!(paints <= 6, "paint is paced, got {paints} for 40 motions");

        // Release: the latest preview is the final, queued on the busy slot.
        assert_eq!(volume_slider_release(&mut machine, &mut gesture, &available(0.60)), None);
        assert!(!gesture.active());
        assert!((machine.display().expect("the held final") - 0.60).abs() < 1e-9, "the held final outranks the echo");
        // A second end event (release + leave) commits nothing.
        assert_eq!(volume_slider_release(&mut machine, &mut gesture, &available(0.60)), None);
    }

    /// F16 S14: motion records the latest value but paints at most once per
    /// pace window; the paced tick flushes exactly the latest value.
    #[test]
    fn s14_motion_paints_once_per_frame_and_the_tick_flushes_the_latest() {
        let t0 = Instant::now();
        let mut gesture = SliderGesture::new();
        gesture.begin(0.10, t0);
        assert!(!gesture.motion(0.20, t0 + Duration::from_millis(2)).paint);
        assert!(!gesture.motion(0.30, t0 + Duration::from_millis(4)).paint);
        assert_eq!(gesture.preview(), Some(0.30), "the latest wins immediately");
        assert_eq!(
            gesture.pace_tick(t0 + Duration::from_millis(10)),
            None,
            "an early tick paints nothing"
        );
        assert_eq!(
            gesture.pace_tick(t0 + Duration::from_millis(16)).map(|step| step.value),
            Some(0.30),
            "one paced paint, latest value"
        );
        assert_eq!(gesture.pace_tick(t0 + Duration::from_millis(32)), None);
    }

    /// F16 S14: the brightness half of the same rule on the real gamma
    /// machine: a fast burst is frame paced (bounded writes and paints), the
    /// preview is the latest pointer value, and the release applies the
    /// final immediately.
    #[test]
    fn s14_a_fast_brightness_burst_is_coalesced_and_the_release_applies_the_final() {
        use brightness::{GammaState, RampState, Step};
        let t0 = Instant::now();
        let mut gamma = GammaState::new();
        gamma.mark_acquired(vec![RampState::Ready(256)]);
        let mut gesture = SliderGesture::new();

        let mut writes = 0;
        let mut last_applied = None;
        let step = gesture.begin(0.50, t0);
        if let Step::Apply(v) = gamma.target(step.value as f32, t0) {
            writes += 1;
            last_applied = Some(v);
        }
        let mut paints = 1;
        for i in 1..=40u32 {
            let t = t0 + Duration::from_millis(u64::from(i) * 2);
            let value = 0.50 + f64::from(i) / 200.0;
            let step = gesture.motion(value, t);
            if let Step::Apply(v) = gamma.target(step.value as f32, t) {
                writes += 1;
                last_applied = Some(v);
            }
            if step.paint {
                paints += 1;
            }
        }
        assert!(writes <= 6, "gamma writes are frame paced, got {writes}");
        assert!(paints <= 6, "paints are frame paced, got {paints}");
        let final_step = gesture.release().expect("the final value");
        let final_value = final_step.value as f32;
        if let Step::Apply(v) = gamma.commit(final_value, t0 + Duration::from_millis(100)) {
            last_applied = Some(v);
        }
        assert_eq!(last_applied, Some(final_value), "the release guarantees the final value");
        assert!(!gamma.pending(), "nothing waits after the release");
    }
}


/// F17 T12: the dashboard drawer's request latches — the pure decision
/// core of `sync_dashboard_state`, driven directly (no Wayland
/// connection): the open/close cycles, the bongo toggle and the
/// one-log-per-session flag, all through the production machine.
#[cfg(test)]
mod dashboard_latches {
    use super::*;

    /// The rig mirrors the production sync shape: `open_tab` runs the
    /// latch decisions for a visible Dashboard tab (deciding the bongo
    /// decode, then resolving it like `crate::gif::decode` would) and
    /// `close` runs the closed branch (latches reset, assets dropped).
    struct Rig {
        latches: DashboardLatches,
        has_frames: bool,
        has_avatar: bool,
        fail_decode: bool,
        /// Cumulative decode attempts (successes and failures).
        decode_attempts: u32,
        /// Cumulative avatar worker requests.
        avatar_requests: u32,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                latches: DashboardLatches::default(),
                has_frames: false,
                has_avatar: false,
                fail_decode: false,
                decode_attempts: 0,
                avatar_requests: 0,
            }
        }

        /// One sync with the drawer open and the Dashboard tab showing.
        fn open_tab(&mut self, bongo_enabled: bool) {
            if self.latches.bongo_decode(bongo_enabled, self.has_frames) {
                self.decode_attempts += 1;
                if !self.fail_decode {
                    self.has_frames = true;
                }
            }
            if self.latches.avatar_request(self.has_avatar, true, true) {
                self.avatar_requests += 1;
                self.has_avatar = true;
            }
        }

        /// The drawer closed: the closed branch of the sync.
        fn close(&mut self) {
            self.latches.closed();
            self.has_frames = false;
            self.has_avatar = false;
        }
    }

    /// THE bug this seam pins: the close used to leave the decode latch
    /// set, so the bongo cat showed only until the first drawer close
    /// and never came back. The latch resets with the drawer.
    #[test]
    fn open_close_open_decodes_the_bongo_again() {
        let mut rig = Rig::new();

        rig.open_tab(true);
        assert!(rig.has_frames, "the first open decodes the bongo");
        assert_eq!(rig.decode_attempts, 1);

        rig.close();
        assert!(!rig.has_frames, "the close frees the frames");

        rig.open_tab(true);
        assert_eq!(rig.decode_attempts, 2, "the second open decodes again");
        assert!(rig.has_frames, "the bongo cat is back after the close");
    }

    /// The bongo toggle off/on while the drawer stays open: the decoded
    /// frames hold across the toggle — the ~1 ms decode runs per drawer
    /// open, not per toggle flick.
    #[test]
    fn bongo_toggle_off_on_holds_the_frames_without_a_redecode() {
        let mut rig = Rig::new();
        rig.open_tab(true);
        assert!(rig.has_frames);

        rig.open_tab(false); // the toggle goes off, the drawer stays open
        assert!(rig.has_frames, "the toggle off keeps the decoded frames");

        rig.open_tab(true); // and back on
        assert_eq!(rig.decode_attempts, 1, "no re-decode: the frames held");
        assert!(rig.has_frames);
    }

    /// The decode latch's twin: a failing asset logs exactly one line
    /// per SESSION — the close must not resurrect the log flag either.
    #[test]
    fn a_failing_decode_logs_once_per_session_across_reopens() {
        let mut rig = Rig::new();
        rig.fail_decode = true;

        rig.open_tab(true);
        assert_eq!(rig.decode_attempts, 1, "the attempt happens even on failure");
        assert!(rig.latches.log_decode_failure(), "the first failure logs");

        rig.close();
        rig.open_tab(true);
        assert_eq!(rig.decode_attempts, 2, "the reopen still attempts");
        assert!(
            !rig.latches.log_decode_failure(),
            "the second failure stays silent — one line per session"
        );
    }

    /// The sibling latch: the avatar worker request resets with the
    /// drawer too (the same closed branch) and holds while the tab
    /// stays visible — exactly one worker read per drawer open.
    #[test]
    fn the_avatar_latch_resets_with_the_drawer_and_holds_while_open() {
        let mut rig = Rig::new();

        rig.open_tab(true);
        assert_eq!(rig.avatar_requests, 1, "one worker read per open");
        rig.open_tab(true);
        assert_eq!(
            rig.avatar_requests, 1,
            "the latch holds while the drawer stays open"
        );

        rig.close();
        rig.open_tab(true);
        assert_eq!(
            rig.avatar_requests, 2,
            "the close resets the request latch — the avatar refetches"
        );
    }
}

/// F11 S2 decision-layer tests — driven through the PRODUCTION reducer and
/// sync gate (`apply_media_event`, `media_sync`, `media_event_is_current`),
/// never through a Shell mirror. Presentation checks compare full pixmaps
/// through the production `draw_bar` path: identical bytes mean identical
/// bars, no island introspection needed.
#[cfg(test)]
mod media_pipeline {
    use super::*;

    /// The injected spawn boundary's fake: records the generation it was
    /// spawned with and every REAL shutdown the lifecycle performs on it.
    struct FakeBackend {
        generation: u64,
        shutdowns: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        sent: std::rc::Rc<std::cell::RefCell<Vec<media::MediaCommand>>>,
    }

    impl MediaBackendHandle for FakeBackend {
        fn shutdown(self) {
            self.shutdowns.borrow_mut().push(self.generation);
        }

        fn send(&self, command: media::MediaCommand) {
            self.sent.borrow_mut().push(command);
        }
    }

    /// The panel artwork seam's fake: records every request and cancel;
    /// classification-refused URLs (the `bad:` scheme here) fail before
    /// any network, exactly like the loader's L11 policy refusal.
    struct FakeArtwork {
        requests: std::cell::RefCell<Vec<String>>,
        cancels: std::cell::Cell<usize>,
        generation: std::cell::Cell<u64>,
    }

    impl FakeArtwork {
        fn new() -> std::rc::Rc<Self> {
            std::rc::Rc::new(Self {
                requests: std::cell::RefCell::new(Vec::new()),
                cancels: std::cell::Cell::new(0),
                generation: std::cell::Cell::new(0),
            })
        }

        fn requests(&self) -> Vec<String> {
            self.requests.borrow().clone()
        }
    }

    impl ArtworkHandle for std::rc::Rc<FakeArtwork> {
        fn request(&self, art_url: &str) -> Result<u64, artwork::ArtworkError> {
            self.requests.borrow_mut().push(art_url.to_string());
            if art_url.starts_with("bad:") {
                return Err(artwork::ArtworkError::SchemeBlocked(art_url.to_string()));
            }
            self.generation.set(self.generation.get() + 1);
            Ok(self.generation.get())
        }

        fn cancel(&self) {
            self.cancels.set(self.cancels.get() + 1);
            self.generation.set(self.generation.get() + 1);
        }

        fn current_generation(&self) -> u64 {
            self.generation.get()
        }
    }

    /// A player with the given identity/status and simple metadata.
    fn player(identity: &str, status: media::PlaybackStatus) -> media::PlayerState {
        media::PlayerState {
            identity: identity.into(),
            status,
            track: media::TrackMeta {
                title: "Song".into(),
                artists: vec!["Artist".into()],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    // -- F17 T19 (S24): the invisible-media-event redraw gate ------------

    #[test]
    fn closed_media_progress_tick_changes_no_visible_pixel_and_needs_no_redraw() {
        // The browser storm, reduced: a Playing player's position advances
        // (and a capability flips) while every media surface is closed.
        // The island shows title/artist/status only, so the summary is
        // byte-identical and the redraw gate stays shut.
        let before = vec![player("brave", media::PlaybackStatus::Playing)];
        let mut after = before.clone();
        after[0].position_micros = Some(42_000_000);
        after[0].can_seek = !after[0].can_seek;
        assert!(!closed_media_event_needs_redraw(
            media_island_summary(&before),
            media_island_summary(&after)
        ));

        // A paused player's metadata churn is equally invisible: nothing
        // plays, the island hides either way.
        let paused_before = vec![player("amberol", media::PlaybackStatus::Paused)];
        let mut paused_after = paused_before.clone();
        paused_after[0].track.title = "Renamed".into();
        assert!(!closed_media_event_needs_redraw(
            media_island_summary(&paused_before),
            media_island_summary(&paused_after)
        ));
    }

    #[test]
    fn closed_media_events_that_change_the_island_still_redraw() {
        // Title change while playing: the island text moves.
        let before = vec![player("brave", media::PlaybackStatus::Playing)];
        let mut after = before.clone();
        after[0].track.title = "Next Song".into();
        assert!(closed_media_event_needs_redraw(
            media_island_summary(&before),
            media_island_summary(&after)
        ));

        // The displayed player switches (a second player starts playing,
        // lower identity wins): same island line count, different source.
        let switched = vec![
            player("a-new", media::PlaybackStatus::Playing),
            player("brave", media::PlaybackStatus::Playing),
        ];
        assert!(closed_media_event_needs_redraw(
            media_island_summary(&before),
            media_island_summary(&switched)
        ));

        // The last playing player pauses: the island hides entirely.
        let paused = vec![player("brave", media::PlaybackStatus::Paused)];
        assert!(closed_media_event_needs_redraw(
            media_island_summary(&before),
            media_island_summary(&paused)
        ));
        // ...and the island REAPPEARS on resume.
        assert!(closed_media_event_needs_redraw(
            media_island_summary(&paused),
            media_island_summary(&before)
        ));
    }

    #[test]
    fn media_island_summary_matches_the_island_module_s_contract() {
        // Playing wins over paused, ties break by identity — the same
        // ordering media_ui::displayed_player pins, so the gate can never
        // disagree with what the (closed) island would have shown.
        let players = vec![
            player("zspotify", media::PlaybackStatus::Playing),
            player("abrave", media::PlaybackStatus::Playing),
        ];
        let (identity, status, text) = media_island_summary(&players).expect("island live");
        assert_eq!((identity.as_str(), status), ("abrave", media::PlaybackStatus::Playing));
        assert_eq!(text, media_ui::island_text(&players[1]));

        // Nothing playing: the island hides — the summary is None, and a
        // Started event with only paused players is NOT a visible change.
        assert_eq!(media_island_summary(&[player("x", media::PlaybackStatus::Paused)]), None);
        assert!(!closed_media_event_needs_redraw(None, None));
    }

    /// Draws through the production path at scale 1 (audio_pipeline's
    /// helper, re-declared here to keep the suites independent).
    fn draw(model: &render::BarModel, w: u32, h: u32) -> tiny_skia::Pixmap {
        let mut engine = render::TextEngine::new();
        let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("pixmap");
        let _ = render::draw_bar(&mut pixmap, &mut engine, model, &render::BarConfig::default(), 1.0);
        pixmap
    }

    /// The Shell's `view()` media field, mirrored onto the test model: the
    /// retained player list lands on the BarModel verbatim (presentation
    /// fixture, not duplicated decision logic).
    fn model(players: &[media::PlayerState]) -> render::BarModel {
        render::BarModel {
            system: None,
            workspaces: Vec::new(),
            focused_app: String::new(),
            focused_app_title: String::new(),
            focused_app_icon: None,
            today: None,
            notif_unseen: 0,
            notif_center: None,
            time_text: "10:30".into(),
            date_text: String::new(),
            popup_open: false,
            brightness: 100.0,
            hover_hora: false,
            hover_button: None,
            tray: Vec::new(),
            audio: audio::AudioState::default(),
            media: players.to_vec(),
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
    fn media_events_update_the_retained_player_list_by_identity() {
        // The production reducer, driven directly.
        let mut players: Vec<media::PlayerState> = Vec::new();

        // Snapshot replaces wholesale.
        apply_media_event(
            &mut players,
            media::MediaEvent::Started(vec![player("amberol", media::PlaybackStatus::Paused)]),
        );
        assert_eq!(players.len(), 1);

        // Appeared/Updated upsert by identity — no duplicates ever.
        apply_media_event(
            &mut players,
            media::MediaEvent::Appeared(player("spotify", media::PlaybackStatus::Playing)),
        );
        assert_eq!(players.len(), 2);
        apply_media_event(
            &mut players,
            media::MediaEvent::Updated(media::PlayerState {
                status: media::PlaybackStatus::Paused,
                ..player("spotify", media::PlaybackStatus::Playing)
            }),
        );
        assert_eq!(players.len(), 2, "upsert, never append");
        let spotify = players.iter().find(|p| p.identity == "spotify").unwrap();
        assert!(spotify.paused());

        // Seeked updates only the addressed player.
        apply_media_event(
            &mut players,
            media::MediaEvent::Seeked {
                identity: "amberol".into(),
                position_micros: 42_000_000,
            },
        );
        assert_eq!(
            players.iter().find(|p| p.identity == "amberol").unwrap().position_micros,
            Some(42_000_000)
        );
        assert_eq!(
            players.iter().find(|p| p.identity == "spotify").unwrap().position_micros,
            None
        );

        // Removed deletes only the addressed player.
        apply_media_event(&mut players, media::MediaEvent::Removed("amberol".into()));
        assert_eq!(
            players.iter().map(|p| p.identity.as_str()).collect::<Vec<_>>(),
            vec!["spotify"]
        );
    }

    #[test]
    fn media_lost_invalidates_playback_and_the_island_stays_hidden() {
        // BLOCK (review) UI side: when the backend reports a lost
        // connection, the retained players are dropped — a stale island
        // must not survive the bus. The frame becomes byte-identical to
        // the idle bar.
        let mut players = vec![player("spotify", media::PlaybackStatus::Playing)];
        apply_media_event(&mut players, media::MediaEvent::Lost("daemon gone".into()));
        assert!(players.is_empty(), "Lost clears the retained list");

        let lost_frame = draw(&model(&players), 400, 40);
        let idle_frame = draw(&model(&[]), 400, 40);
        assert_eq!(lost_frame.data(), idle_frame.data(), "no stale island pixels");
    }

    #[test]
    fn media_paused_players_are_retained_but_draw_exactly_the_idle_bar() {
        // S2: pause hides the island — the frame is BYTE-IDENTICAL to the
        // idle bar — but the player stays retained for T4.
        let mut players = vec![player("spotify", media::PlaybackStatus::Playing)];
        apply_media_event(
            &mut players,
            media::MediaEvent::Started(vec![player("spotify", media::PlaybackStatus::Playing)]),
        );
        assert_eq!(players.len(), 1);

        let playing = draw(&model(&players), 400, 40);
        let idle = draw(&model(&[]), 400, 40);
        assert!(playing.data() != idle.data(), "a playing player must change the frame");

        apply_media_event(
            &mut players,
            media::MediaEvent::Updated(media::PlayerState {
                status: media::PlaybackStatus::Paused,
                ..player("spotify", media::PlaybackStatus::Playing)
            }),
        );
        assert_eq!(players.len(), 1, "paused retained for T4");
        let paused = draw(&model(&players), 400, 40);
        assert_eq!(paused.data(), idle.data(), "paused draws exactly the idle bar");
    }

    #[test]
    fn media_reload_lifecycle_spawns_stops_and_invalidates_stragglers() {
        // BLOCK (review): the reload lifecycle runs the PRODUCTION
        // `MediaLifecycle` — real gate decisions, real generation bumps,
        // real reset and a real (recorded) handle shutdown — with only the
        // spawn boundary injected. No manual simulation.
        let shutdowns = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut lifecycle = MediaLifecycle::<FakeBackend>::new();
        let record = shutdowns.clone();

        // Config composes media: spawn at generation 1.
        let decision = lifecycle.sync(true, |generation| {
            Some(FakeBackend { generation, shutdowns: record.clone(), sent: std::rc::Rc::default() })
        });
        assert_eq!(decision, MediaSync::Spawn);
        assert_eq!(lifecycle.generation, 1);
        assert!(lifecycle.backend.is_some(), "backend owns the handle");

        // Current-generation events apply through the production path.
        lifecycle.handle_event((1, media::MediaEvent::Started(vec![player("spotify", media::PlaybackStatus::Playing)])));
        assert_eq!(lifecycle.players.len(), 1);

        // Reload without changes: no decision, nothing touched.
        let decision = lifecycle.sync(true, |_| panic!("no spawn without a gate decision"));
        assert_eq!(decision, MediaSync::None);
        assert_eq!(lifecycle.generation, 1);

        // Reload drops the module: stop bumps the generation, resets the
        // tracked players, and REALLY shuts the handle down (recorded).
        let decision = lifecycle.sync(false, |_| panic!("no spawn on stop"));
        assert_eq!(decision, MediaSync::Stop);
        assert_eq!(lifecycle.generation, 2);
        assert!(lifecycle.backend.is_none(), "handle consumed by the stop");
        assert!(lifecycle.players.is_empty(), "stop resets the tracked list");
        assert_eq!(*shutdowns.borrow(), vec![1], "the real handle shutdown ran exactly once, for generation 1");

        // In-flight events of the dead generation are stragglers: the
        // gate drops them unapplied.
        lifecycle.handle_event((1, media::MediaEvent::Appeared(player("ghost", media::PlaybackStatus::Playing))));
        assert!(lifecycle.players.is_empty(), "stale generation never resurrects players");

        // Re-add the module: a fresh generation spawns and applies.
        let record = shutdowns.clone();
        let decision = lifecycle.sync(true, |generation| {
            Some(FakeBackend { generation, shutdowns: record.clone(), sent: std::rc::Rc::default() })
        });
        assert_eq!(decision, MediaSync::Spawn);
        assert_eq!(lifecycle.generation, 3);
        lifecycle.handle_event((3, media::MediaEvent::Started(vec![player("amberol", media::PlaybackStatus::Playing)])));
        assert_eq!(lifecycle.players.len(), 1);
        assert_eq!(lifecycle.players[0].identity, "amberol");

        // Dropping the lifecycle stops a still-running backend (ownership
        // is the cleanup contract, like `MediaHandle`'s own Drop).
        drop(lifecycle);
        assert_eq!(*shutdowns.borrow(), vec![1, 3], "drop shuts the running backend down");
    }

    #[test]
    fn media_spawn_failure_degrades_and_the_next_reload_retries() {
        // R4-002 through the production lifecycle: a failed spawn (the
        // boundary returns None) keeps no backend, clears the players, and
        // the NEXT reload retries the spawn exactly once more.
        let shutdowns = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut lifecycle = MediaLifecycle::<FakeBackend>::new();

        let decision = lifecycle.sync(true, |_| None);
        assert_eq!(decision, MediaSync::Spawn);
        assert_eq!(lifecycle.generation, 1, "the failed generation still burned");
        assert!(lifecycle.backend.is_none(), "no backend to own");

        lifecycle.handle_event((1, media::MediaEvent::Started(vec![player("spotify", media::PlaybackStatus::Playing)])));
        assert_eq!(lifecycle.players.len(), 1, "the gate itself is unaffected");

        // Reload with the module still composed: retry the spawn.
        let record = shutdowns.clone();
        let decision = lifecycle.sync(true, |generation| {
            Some(FakeBackend { generation, shutdowns: record.clone(), sent: std::rc::Rc::default() })
        });
        assert_eq!(decision, MediaSync::Spawn);
        assert_eq!(lifecycle.generation, 2);
        assert!(lifecycle.backend.is_some(), "the retry spawned a backend");
    }

    #[test]
    fn media_island_draws_at_genuinely_different_output_widths() {
        // BLOCK (review): multiple outputs are DIFFERENT widths, not the
        // same model drawn twice at one width — and each output's playing
        // frame must change visible pixels against the idle frame OF THE
        // SAME width (a data-length difference alone would be trivial:
        // different canvas sizes differ anyway).
        let mut players = vec![player("spotify", media::PlaybackStatus::Playing)];
        apply_media_event(
            &mut players,
            media::MediaEvent::Started(vec![player("spotify", media::PlaybackStatus::Playing)]),
        );
        let playing_model = model(&players);
        for width in [1920u32, 800u32] {
            let idle = draw(&model(&[]), width, 40);
            let playing = draw(&playing_model, width, 40);
            assert_eq!(
                playing.data().len(),
                idle.data().len(),
                "same canvas at {width}px — the comparison is pixel-wise"
            );
            assert_ne!(
                playing.data(),
                idle.data(),
                "visible media pixels at {width}px, playing vs idle of the SAME width"
            );
        }
    }

    // --- F11 T4: the panel's artwork lifecycle (production ArtworkPanel
    // logic through the injected seam — offline, no transport) ---

    const COVER: &str = "https://cdn.example/cover.png";
    const NEXT: &str = "https://cdn.example/next.png";

    /// A small real pixmap for Loaded events (decoded pixels, no
    /// fixtures): the artwork pipeline carries tiny_skia Pixmaps.
    fn tiny_art() -> tiny_skia::Pixmap {
        let mut pixmap = tiny_skia::Pixmap::new(3, 2).expect("pixmap");
        pixmap.data_mut().fill(200);
        pixmap
    }

    #[test]
    fn panel_open_requests_artwork_once_per_source() {
        let fake = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();

        // First open with a source: exactly one request, lazily spawned.
        assert!(panel.sync(Some(COVER), || std::rc::Rc::clone(&fake)));
        assert_eq!(fake.requests(), vec![COVER.to_string()]);

        // Same source again (media event, re-open tail): hold — never a
        // duplicate network fetch.
        assert!(!panel.sync(Some(COVER), || std::rc::Rc::clone(&fake)));
        assert_eq!(fake.requests().len(), 1);

        // Never requested anything = never spawned a loader.
        let mut idle = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        assert!(!idle.sync(None, || panic!("no source, no loader")));
    }

    #[test]
    fn loaded_artwork_applies_and_stale_events_never_do() {
        let fake = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        panel.sync(Some(COVER), || std::rc::Rc::clone(&fake));
        let generation = fake.generation.get();

        // The current generation's Loaded applies (image stored).
        assert!(panel.handle_event((generation, artwork::ArtworkEvent::Loaded(tiny_art()))));
        assert!(panel.art().is_some());

        // A straggler of an older generation drops unapplied.
        assert!(!panel.handle_event((
            generation.saturating_sub(1),
            artwork::ArtworkEvent::Loaded(tiny_art())
        )));

        // Events after close never apply — the loader is gone.
        panel.close();
        assert!(!panel.handle_event((generation, artwork::ArtworkEvent::Loaded(tiny_art()))));
        assert!(panel.art().is_none());
    }

    #[test]
    fn changed_source_supersedes_and_clears_the_old_image() {
        let fake = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        panel.sync(Some(COVER), || std::rc::Rc::clone(&fake));
        panel.handle_event((1, artwork::ArtworkEvent::Loaded(tiny_art())));
        assert!(panel.art().is_some());

        // Track change: the OLD image must not label the NEW track —
        // cleared immediately, one request for the new source.
        assert!(panel.sync(Some(NEXT), || std::rc::Rc::clone(&fake)));
        assert!(panel.art().is_none(), "stale artwork never labels a new track");
        assert_eq!(fake.requests(), vec![COVER.to_string(), NEXT.to_string()]);
    }

    #[test]
    fn missing_source_cancels_and_clears() {
        let fake = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        panel.sync(Some(COVER), || std::rc::Rc::clone(&fake));
        panel.handle_event((1, artwork::ArtworkEvent::Loaded(tiny_art())));

        // The displayed source disappears (sourceless track, Lost): L14's
        // cancel contract — nothing outstanding may survive.
        assert!(panel.sync(None, || panic!("cancel must not spawn")));
        assert_eq!(fake.cancels.get(), 1);
        assert!(panel.art().is_none());

        // Nothing outstanding: a second sync neither cancels nor spawns.
        assert!(!panel.sync(None, || panic!("no source, no loader")));
        assert_eq!(fake.cancels.get(), 1);
    }

    #[test]
    fn close_cancels_and_drops_everything() {
        let fake = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        panel.sync(Some(COVER), || std::rc::Rc::clone(&fake));
        panel.handle_event((1, artwork::ArtworkEvent::Loaded(tiny_art())));

        assert!(panel.close());
        assert_eq!(fake.cancels.get(), 1, "cancel-on-close (L14)");
        assert!(panel.art().is_none());

        // Closing an already-closed panel: no double cancel, no change.
        assert!(!panel.close());
        assert_eq!(fake.cancels.get(), 1);
    }

    #[test]
    fn failed_load_shows_placeholder_without_retrying() {
        let fake = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();

        // Transport failure after an accepted request: the image stays
        // absent (the placeholder draws) and the source is NOT retried
        // per event — one attempt per source, like audio's no-retry
        // contract; a close/open cycle starts fresh (user-triggered).
        panel.sync(Some(COVER), || std::rc::Rc::clone(&fake));
        assert!(panel.handle_event((1, artwork::ArtworkEvent::Failed(
            artwork::ArtworkError::TransportFailed("boom".into())
        ))));
        assert!(panel.art().is_none());
        assert!(!panel.sync(Some(COVER), || std::rc::Rc::clone(&fake)));
        assert_eq!(fake.requests().len(), 1);

        // A refused source (L11 policy) never reaches the network and
        // leaves nothing requested: a later valid source still requests.
        let refused = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        panel.sync(Some("bad:_scheme"), || std::rc::Rc::clone(&refused));
        assert_eq!(refused.requests(), vec!["bad:_scheme".to_string()]);
        assert!(panel.sync(Some(COVER), || std::rc::Rc::clone(&refused)));
        assert_eq!(
            refused.requests(),
            vec!["bad:_scheme".to_string(), COVER.to_string()]
        );
        panel.handle_event((refused.generation.get(), artwork::ArtworkEvent::Loaded(tiny_art())));
        assert!(panel.art().is_some());
    }

    // --- F11 T4 verification round: regressions for the independent
    // review findings. Each pins the REQUIRED semantics; they fail on
    // the current code by construction. ---

    #[test]
    fn close_reopen_never_reuses_a_generation() {
        let fake = FakeArtwork::new();
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        let spawn = || {
            // Each RECREATED loader restarts its generation clock — the
            // production property that made close+reopen accept a stale
            // generation-1 result again.
            fake.generation.set(0);
            std::rc::Rc::clone(&fake)
        };
        panel.sync(Some(COVER), spawn);
        let first = fake.generation.get();
        panel.handle_event((first, artwork::ArtworkEvent::Loaded(tiny_art())));
        assert!(panel.art().is_some());

        // Close, then reopen on the SAME source: the session loader must
        // be kept and cancelled, never dropped and recreated — a fresh
        // clock would accept the FIRST request's queued Loaded(1) again.
        panel.close();
        panel.sync(Some(COVER), spawn);
        assert!(
            !panel.handle_event((1, artwork::ArtworkEvent::Loaded(tiny_art()))),
            "a generation-1 result of the FIRST request is stale forever"
        );
        assert!(
            panel.art().is_none(),
            "stale artwork must not repaint the reopened panel"
        );
        let current = fake.generation.get();
        assert!(panel.handle_event((current, artwork::ArtworkEvent::Loaded(tiny_art()))));
        assert!(panel.art().is_some(), "the fresh request still applies");
    }

    #[test]
    fn the_loader_is_created_once_and_never_recreated() {
        let fake = FakeArtwork::new();
        let spawns = std::cell::Cell::new(0);
        let mut panel = ArtworkPanel::<std::rc::Rc<FakeArtwork>>::new();
        {
            let spawns = &spawns;
            let mut spawn = || {
                spawns.set(spawns.get() + 1);
                fake.generation.set(0);
                std::rc::Rc::clone(&fake)
            };
            // First real source: lazily created exactly once.
            panel.sync(Some(COVER), &mut spawn);
            assert_eq!(spawns.get(), 1);
            // Sourceless display (absence): no spawn.
            panel.sync(None, || panic!("absence must not spawn"));
            // Refused source (L11): cancel, keep.
            panel.sync(Some("bad:_scheme"), &mut spawn);
            // Valid source: the same loader serves it.
            panel.sync(Some(COVER), &mut spawn);
            // Close (hide): cancel, keep.
            panel.close();
            // Reopen: the same loader again — recreation would restart
            // its generation clock and let stale queued results through.
            panel.sync(Some(COVER), &mut spawn);
        }
        assert_eq!(
            spawns.get(),
            1,
            "close, absence, refusal and reopen must never recreate the loader"
        );
    }

    #[test]
    fn the_press_snapshot_binds_only_on_submitted_host_frames() {
        let card = |identity: &str| crate::media_panel::MediaCardModel {
            identity: identity.into(),
            owner: ":1.x".into(),
            status: media::PlaybackStatus::Paused,
            title: "Song".into(),
            artists: String::new(),
            art_url: String::new(),
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            art: None,
        };
        // L19 blocker 1 — corrected expectation: a NON-HOST draw is a
        // NO-OP, never a clear (the L18 draft conflated non-host drawing
        // with actual closure, so host A submits, B redraws, A's press
        // went inert). Closure and host changes clear at their own paths.
        // Test A pending / B drawing (the verification scenario): output
        // A builds a model but its bar has no size yet — it never draws;
        // output B submits a real non-host frame.
        let mut snapshot = Some(card("a"));
        // A: model build only, no submission — the snapshot must not move.
        assert!(
            !bind_panel_card(false, true, Some(card("a")), &mut snapshot),
            "a pending bar's model build decides nothing"
        );
        assert_eq!(snapshot.as_ref().map(|c| c.identity.as_str()), Some("a"));
        // B (non-host) submits a frame: NO-OP — the snapshot survives so
        // A's visible panel stays pressable.
        assert!(
            !bind_panel_card(true, false, Some(card("b")), &mut snapshot),
            "a non-host draw must not touch the snapshot"
        );
        assert_eq!(
            snapshot.as_ref().map(|c| c.identity.as_str()),
            Some("a"),
            "host A's card survives B's redraw"
        );
        // Host A submits (same card): binds, no change.
        assert!(!bind_panel_card(true, true, Some(card("a")), &mut snapshot));
        assert_eq!(snapshot.as_ref().map(|c| c.identity.as_str()), Some("a"));
        // Host A submits a changed card: binds.
        assert!(bind_panel_card(true, true, Some(card("b")), &mut snapshot));
        assert_eq!(snapshot.as_ref().map(|c| c.identity.as_str()), Some("b"));
        // Host A submits with no displayed player: binds None.
        assert!(bind_panel_card(true, true, None, &mut snapshot));
        assert!(snapshot.is_none());
    }

    #[test]
    fn lower_index_removal_preserves_the_submitted_target_for_immediate_commands() {
        let card = |identity: &str| crate::media_panel::MediaCardModel {
            identity: identity.into(),
            owner: ":1.x".into(),
            status: media::PlaybackStatus::Paused,
            title: "Song".into(),
            artists: String::new(),
            art_url: String::new(),
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            art: None,
        };
        // L20 residual (RED first): a lower-index removal REINDEXES the
        // SAME physical host — the panel's rendered frame is unchanged
        // and no new submission is scheduled, so the submitted target
        // MUST survive and a command must fire immediately without any
        // redraw. (The incumbent L19 gate did treat the reindex as a host
        // change — the RED run failed exactly there; the gate is gone and
        // this contract below is the pin.)
        // Production decision logic: host 2, remove output 0 → the same
        // host now at index 1.
        assert_eq!(audio_panel_host_after_removal(Some(2), 0), Some(1));
        // The host's panel frame submitted with the player displayed:
        let mut snapshot = None;
        assert!(bind_panel_card(true, true, Some(card("spotify")), &mut snapshot));
        assert_eq!(snapshot.as_ref().map(|c| c.identity.as_str()), Some("spotify"));
        // After the reindexing removal the target is still bound and a
        // command fires immediately — no redraw, no rebind needed:
        assert_eq!(
            media_panel::transport_command(
                snapshot.as_ref().expect("the target survived the reindex"),
                media_panel::MediaButton::PlayPause,
            ),
            Some(media::MediaCommand::Play {
                identity: "spotify".into(),
                owner: ":1.x".into(),
            })
        );
        // Unrelated removal: host unchanged, snapshot untouched — the
        // same rule.
        assert_eq!(audio_panel_host_after_removal(Some(1), 3), Some(1));
        // Host death: the panel closes (the reset path clears the target).
        assert_eq!(audio_panel_host_after_removal(Some(1), 1), None);
    }

    #[test]
    fn media_failures_get_their_own_line_and_never_clear_the_audio_failure() {
        let audio = Some("No se pudo aplicar a salida: boom".to_string());
        let mut media_line: Option<String> = None;
        // A media STATE event (any non-failure, incl. Seeked): clears
        // only the media line — the F10 audio failure must survive.
        assert!(!status_row_after_media_event(None, &mut media_line));
        assert_eq!(
            audio.as_deref(),
            Some("No se pudo aplicar a salida: boom"),
            "Seeked and every other media state event must not clear the audio failure"
        );
        // A media command failure gets its OWN line. L19 blocker 2 —
        // corrected expectation: it must NOT delete the F10 audio
        // failure; the audio line survives the media failure and every
        // following media event until AUDIO recovery (the audio
        // backend's own resync).
        assert!(status_row_after_media_event(
            Some(("spotify".to_string(), "player replaced: owner changed".to_string())),
            &mut media_line,
        ));
        assert_eq!(
            media_line.as_deref(),
            Some("No se pudo enviar a spotify: player replaced: owner changed")
        );
        assert_eq!(
            audio.as_deref(),
            Some("No se pudo aplicar a salida: boom"),
            "the audio failure survives a media failure until audio recovery"
        );
        // Following media events keep preserving the audio failure (the
        // event's return value here is legitimately true: it clears the
        // media line the failure just set — the ROW changed, the audio
        // line did not).
        status_row_after_media_event(None, &mut media_line);
        assert_eq!(
            audio.as_deref(),
            Some("No se pudo aplicar a salida: boom"),
            "preserved through following media events"
        );
        assert!(media_line.is_none(), "only the media line cleared");
    }

    #[test]
    fn backend_send_extends_the_seam_with_commands() {
        // The T4 command seam: sends record through the fake exactly as
        // production forwards to MediaHandle::send (nonblocking).
        let sent = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let backend = FakeBackend {
            generation: 7,
            shutdowns: std::rc::Rc::default(),
            sent: std::rc::Rc::clone(&sent),
        };
        backend.send(media::MediaCommand::PlayPause {
            identity: "spotify".into(),
            owner: ":1.42".into(),
        });
        assert_eq!(
            *sent.borrow(),
            vec![media::MediaCommand::PlayPause {
                identity: "spotify".into(),
                owner: ":1.42".into(),
            }]
        );
    }
}

/// F13 T3: integrated validation of the OSD wiring with fakes only —
/// `audio::AudioEvent` → the exact pure helpers `handle_audio_event` and
/// `sync_audio_backend` call (`osd_snapshots`, `osd_observe_audio`,
/// `osd_observe_stream_lost`, `osd_observe_unavailable`) → `osd::Osd`.
/// No backend thread runs, no real audio is touched, no Wayland surface
/// exists (the overlay's lifecycle has its own tests in `osd/window.rs`).
/// S2: an external mute is a plain State snapshot — the same path the
/// shell's own writes ride — so the OSD sees it without new shortcuts.
#[cfg(test)]
mod osd_pipeline {
    use super::*;

    /// `Instant` anchor with offsets; the wiring never reads the clock.
    struct Clock(Instant);

    impl Clock {
        fn at(&self, ms: u64) -> Instant {
            self.0 + Duration::from_millis(ms)
        }
    }

    fn device(volume: f64, muted: bool) -> audio::DeviceState {
        audio::DeviceState {
            volume: Some(volume),
            muted,
            available: true,
            ..Default::default()
        }
    }

    fn audio_state(output: audio::DeviceState, mic: audio::DeviceState) -> audio::AudioState {
        audio::AudioState { output, mic, ..Default::default() }
    }

    #[test]
    fn snapshots_map_volume_mute_and_normalize_unavailable() {
        let state = audio_state(device(0.75, false), device(0.6, true));
        let (output, mic) = osd_snapshots(&state);
        assert_eq!(output, osd::DeviceSnapshot::available(Some(0.75), false));
        assert_eq!(mic, osd::DeviceSnapshot::available(Some(0.6), true));
        // An unavailable device's zeroed/bogus fields collapse canonically
        // at the mapping seam, so `name`/`reason` can never reach the OSD.
        let bogus = audio::DeviceState {
            volume: Some(1.0),
            muted: true,
            available: false,
            ..Default::default()
        };
        let (output, mic) =
            osd_snapshots(&audio_state(bogus, audio::DeviceState::default()));
        assert_eq!(output, osd::DeviceSnapshot::default(), "unavailable output collapses");
        assert_eq!(mic, osd::DeviceSnapshot::default(), "unavailable mic collapses");
    }

    #[test]
    fn external_mute_via_plain_snapshot_triggers_output_osd() {
        let c = Clock(Instant::now());
        let mut osd = osd::Osd::new();
        // Startup: the backend's first snapshot is the silent baseline.
        assert!(!osd_observe_audio(&mut osd, &audio_state(device(0.75, false), device(0.6, false)), c.at(0)));
        // An external app (or keyboard) muted the output: the change rides
        // the same only-on-change snapshot path as any other event (S2).
        assert!(osd_observe_audio(&mut osd, &audio_state(device(0.75, true), device(0.6, false)), c.at(500)));
        assert_eq!(
            osd.active(),
            Some(osd::OsdKind::Output { volume: Some(0.75), muted: true }),
            "external mute pops the output indicator"
        );
    }

    #[test]
    fn forced_duplicate_neither_triggers_nor_refreshes_window() {
        let c = Clock(Instant::now());
        let mut osd = osd::Osd::new();
        osd_observe_audio(&mut osd, &audio_state(device(0.75, false), device(0.6, false)), c.at(0));
        assert!(osd_observe_audio(&mut osd, &audio_state(device(0.75, true), device(0.6, false)), c.at(0)));
        // WriteFailed's forced resync re-sends identical state: forced does
        // not mean changed — no retrigger, no window refresh.
        assert!(!osd_observe_audio(&mut osd, &audio_state(device(0.75, true), device(0.6, false)), c.at(1000)));
        assert!(!osd.tick(c.at(1000)), "duplicate must not push the deadline out");
        assert!(osd.tick(c.at(osd::OSD_VISIBLE.as_millis() as u64)), "expires at 1.5s, not 2.5s");
    }

    #[test]
    fn availability_transitions_never_trigger_and_rebaseline() {
        let c = Clock(Instant::now());
        let mut osd = osd::Osd::new();
        osd_observe_audio(&mut osd, &audio_state(device(0.75, false), device(0.6, false)), c.at(0));
        // The output goes away: `DeviceState::unavailable` leaves zeroed
        // fields behind — surfacing them would show a bogus 0%.
        assert!(!osd_observe_audio(
            &mut osd,
            &audio_state(
                audio::DeviceState { volume: None, muted: false, available: false, ..Default::default() },
                device(0.6, false),
            ),
            c.at(100),
        ));
        assert_eq!(osd.active(), None);
        // Its return is a silent re-baseline too, whatever it carried.
        assert!(!osd_observe_audio(&mut osd, &audio_state(device(0.5, false), device(0.6, false)), c.at(200)));
        assert_eq!(osd.active(), None);
        // The NEXT real change after the re-baseline triggers normally.
        assert!(osd_observe_audio(&mut osd, &audio_state(device(0.5, true), device(0.6, false)), c.at(300)));
        assert_eq!(osd.active(), Some(osd::OsdKind::Output { volume: Some(0.5), muted: true }));
    }

    #[test]
    fn stream_lost_rebaselines_the_mic_so_revival_is_silent() {
        let c = Clock(Instant::now());
        let mut osd = osd::Osd::new();
        osd_observe_audio(&mut osd, &audio_state(device(0.75, false), device(0.6, false)), c.at(0));
        // StreamLost: the mic now reads unknown (R1-1). Its memory must be
        // re-baselined silently — the on-demand Refresh that revives the
        // stream may report a moved level without popping the OSD.
        osd_observe_stream_lost(&mut osd, c.at(100));
        assert_eq!(osd.active(), None);
        assert!(!osd_observe_audio(&mut osd, &audio_state(device(0.75, false), device(0.9, false)), c.at(200)),
            "revival snapshot with a moved level is the silent re-baseline");
        assert_eq!(osd.active(), None);
        // The next real mic change after revival triggers normally.
        assert!(osd_observe_audio(&mut osd, &audio_state(device(0.75, false), device(0.9, true)), c.at(300)));
        assert_eq!(osd.active(), Some(osd::OsdKind::Mic { volume: Some(0.9), muted: true }));
    }

    #[test]
    fn backend_stop_rebaselines_both_devices_silently() {
        let c = Clock(Instant::now());
        let mut osd = osd::Osd::new();
        osd_observe_audio(&mut osd, &audio_state(device(0.75, false), device(0.6, false)), c.at(0));
        // Live reload removed the audio module: both devices are unknown.
        osd_observe_unavailable(&mut osd, osd::OsdDevice::Output, c.at(100));
        osd_observe_unavailable(&mut osd, osd::OsdDevice::Mic, c.at(100));
        // A re-enabled backend's first snapshot is a fresh silent baseline.
        assert!(!osd_observe_audio(&mut osd, &audio_state(device(1.0, false), device(0.3, false)), c.at(200)));
        assert_eq!(osd.active(), None);
        assert!(osd_observe_audio(&mut osd, &audio_state(device(1.0, false), device(0.3, true)), c.at(300)));
    }

    #[test]
    fn brightness_seed_makes_the_first_real_change_trigger() {
        let c = Clock(Instant::now());
        let mut osd = osd::Osd::new();
        // Startup seed: the shell's initial value is the silent baseline —
        // seeding it is what makes the FIRST drag pop the indicator.
        assert!(!osd.observe_brightness(100.0, c.at(0)));
        assert_eq!(osd.active(), None);
        assert!(osd.observe_brightness(70.0, c.at(100)));
        assert_eq!(osd.active(), Some(osd::OsdKind::Brightness { value: 70.0 }));
        // Duplicates (same value re-stored) never retrigger.
        assert!(!osd.observe_brightness(70.0, c.at(200)));
    }

    #[test]
    fn release_and_leave_both_finish_a_brightness_drag_exactly_once() {
        // T1 S2 contract: a drag finalizes on release AND on leave — a
        // pointer that leaves the surface never sees its release, so the
        // leave must finalize too — while motion only steers the value.
        assert!(drag_ends_brightness(DragEndEvent::Release));
        assert!(
            drag_ends_brightness(DragEndEvent::Leave),
            "a leave swallows the release: it must finalize the drag"
        );
        assert!(!drag_ends_brightness(DragEndEvent::Motion));

        // The latch is consumed exactly once: the first end commits, any
        // second end (release after leave, leave after release) is a no-op —
        // no double commit — and a stale later motion finds no drag.
        let mut latched = true;
        assert!(brightness_drag_end(&mut latched), "first end commits");
        assert!(!latched, "the latch is consumed");
        assert!(!brightness_drag_end(&mut latched), "no double commit");
        assert!(!brightness_drag_end(&mut false), "no drag: nothing to finish");
        assert!(!drag_ends_brightness(DragEndEvent::Motion));
    }

    #[test]
    fn brightness_write_dispatches_to_the_overlay_show() {
        // Regression for the verified blocker: store_brightness fed the
        // state machine but IGNORED its return and never dispatched — the
        // brightness OSD was absent while the previous indicator stayed up.
        // This drives the exact free seam the Shell's store_brightness
        // method wraps, with a fake show sink, so the observe→dispatch
        // chain is pinned for real, not just the model underneath it. (F13
        // T1 S4: the gammastep debounce flag is gone; the live gamma push
        // lives in the Shell wrapper, not in this seam.)
        let c = Clock(Instant::now());
        let mut brightness = 100.0_f32;
        let mut osd = osd::Osd::new();
        let mut shown: Vec<osd::OsdKind> = Vec::new();
        // Production seeds the OSD's brightness baseline at startup (main);
        // mirror it here, then the shell's initial value is already known.
        assert!(!osd.observe_brightness(brightness, c.at(0)), "the seed is silent");
        // A same-value write is unchanged: silent, and nothing dispatches.
        assert!(!store_brightness(
            &mut brightness,
            &mut osd,
            100.0,
            c.at(0),
            &mut |kind| shown.push(kind),
        ));
        assert!(shown.is_empty(), "an unchanged write must not dispatch");
        // A real drag: value moves AND the overlay's show receives the
        // brightness kind.
        assert!(store_brightness(
            &mut brightness,
            &mut osd,
            70.0,
            c.at(100),
            &mut |kind| shown.push(kind),
        ));
        assert_eq!(brightness, 70.0);
        assert_eq!(
            shown,
            vec![osd::OsdKind::Brightness { value: 70.0 }],
            "a real brightness change must dispatch to the overlay's show"
        );
        // A duplicate value dispatches nothing.
        let mut shown_again: Vec<osd::OsdKind> = Vec::new();
        assert!(!store_brightness(
            &mut brightness,
            &mut osd,
            70.0,
            c.at(200),
            &mut |kind| shown_again.push(kind),
        ));
        assert!(shown_again.is_empty());
    }

    // --- F16 S7: the OSD panel's press and wheel decisions --------------

    use render::controls::SliderKind;

    #[test]
    fn an_osd_press_begins_a_drag_only_for_a_live_control() {
        // A live sink: the volume column begins a drag at the fraction.
        assert_eq!(
            osd_press_decision(Some((SliderKind::Volume, 0.75)), true),
            OsdPress::Volume(0.75)
        );
        // An unavailable sink consumes the press silently: no drag, no
        // retry (the F10 panel's rule, the dimmed column's contract).
        assert_eq!(
            osd_press_decision(Some((SliderKind::Volume, 0.75)), false),
            OsdPress::Inert
        );
        // Brightness is always live (the gamma rig owns it).
        assert_eq!(
            osd_press_decision(Some((SliderKind::Brightness, 0.5)), true),
            OsdPress::Brightness(0.5)
        );
        // The panel has no mic column; a stray Mic slot is inert, and a
        // press off every column routes nothing.
        assert_eq!(osd_press_decision(Some((SliderKind::Mic, 0.5)), true), OsdPress::Inert);
        assert_eq!(osd_press_decision(None, true), OsdPress::Inert);
    }

    #[test]
    fn an_osd_wheel_step_rides_the_existing_volume_command() {
        // Up scrolls louder from the sink's current value: one SetVolume.
        assert_eq!(
            osd_wheel_volume(Some(0.3), true, true),
            Some(audio::AudioCommand::SetVolume(audio::Device::Output, 0.35))
        );
        // Down scrolls quieter; the floor clamps at silence.
        assert_eq!(
            osd_wheel_volume(Some(0.3), true, false),
            Some(audio::AudioCommand::SetVolume(audio::Device::Output, 0.25))
        );
        assert_eq!(
            osd_wheel_volume(Some(0.02), true, false),
            Some(audio::AudioCommand::SetVolume(audio::Device::Output, 0.0))
        );
        // An unavailable sink never retries: no command at all.
        assert_eq!(osd_wheel_volume(Some(0.5), false, true), None);
    }

    #[test]
    fn an_osd_wheel_step_writes_the_gamma_rigs_range() {
        // Up and down step the single brightness write path's value;
        // both bounds clamp.
        assert_eq!(osd_wheel_brightness(60.0, true), 65.0);
        assert_eq!(osd_wheel_brightness(60.0, false), 55.0);
        assert_eq!(osd_wheel_brightness(98.0, true), 100.0);
        assert_eq!(osd_wheel_brightness(22.0, false), 20.0);
    }

    #[test]
    fn the_wheel_direction_reads_value120_and_touchpad_fallback() {
        // A wheel notch: ±120 per step (up is positive).
        assert_eq!(
            wheel_direction(AxisScroll { absolute: 10.0, discrete: 1, value120: 120, relative_direction: None, stop: false }),
            Some(true)
        );
        assert_eq!(
            wheel_direction(AxisScroll { absolute: -10.0, discrete: -1, value120: -120, relative_direction: None, stop: false }),
            Some(false)
        );
        // A touchpad's continuous scroll carries no value120: the
        // absolute sign decides.
        assert_eq!(
            wheel_direction(AxisScroll { absolute: 4.5, discrete: 0, value120: 0, relative_direction: None, stop: false }),
            Some(true)
        );
        assert_eq!(
            wheel_direction(AxisScroll { absolute: -0.5, discrete: 0, value120: 0, relative_direction: None, stop: false }),
            Some(false)
        );
        // Nothing measurable decides nothing.
        assert_eq!(
            wheel_direction(AxisScroll { absolute: 0.0, discrete: 0, value120: 0, relative_direction: None, stop: false }),
            None
        );
    }

    #[test]
    fn an_early_keyboard_capability_is_remembered_never_dropped() {
        // Defect 1 of the L8 review: the initial roundtrip can deliver the
        // keyboard capability before the event loop exists. The plan must
        // remember it (and register later), not ignore it.
        assert_eq!(
            keyboard_capability_plan(true, false, false),
            KeyboardCapability::Remember
        );
        assert_eq!(
            keyboard_capability_plan(true, false, true),
            KeyboardCapability::Register
        );
        assert_eq!(
            keyboard_capability_plan(true, true, true),
            KeyboardCapability::Ignore,
            "one keyboard, never a second registration"
        );
        assert_eq!(
            keyboard_capability_plan(false, false, true),
            KeyboardCapability::Ignore,
            "no capability, nothing to register"
        );
    }

    #[test]
    fn one_launcher_owns_the_shells_keyboard_grab() {
        // Defect 5 of the L8 review: two outputs' launchers could both hold
        // Exclusive. The recorded owner wins while open; a stale record
        // falls back to the first open frame; nothing open owns nothing.
        assert_eq!(arbitrate_launcher_owner(Some(1), &[0, 1]), Some(1));
        assert_eq!(arbitrate_launcher_owner(Some(3), &[0, 1]), Some(0), "stale record");
        assert_eq!(arbitrate_launcher_owner(None, &[2]), Some(2));
        assert_eq!(arbitrate_launcher_owner(Some(0), &[]), None);
    }

    #[test]
    fn the_wifi_entry_grab_follows_its_page_visibility() {
        // F18 T2 (S4), L7: the central grab invariant's decision. An OSD
        // announcement, a drawer opening or another popout taking the
        // box all hide the entry's page WITHOUT any of the entry's own
        // close paths running — the page stops being visible, so the
        // Exclusive grab must stop being held.
        use desktop::popout::Popout;
        // Visible: the Wi-Fi popout showing pixels.
        assert!(wifi_entry_page_visible(Some(&Popout::Wifi), true));
        // Hidden: another popout took the box (the old takeover rule).
        assert!(!wifi_entry_page_visible(Some(&Popout::ActiveWindow), true));
        assert!(!wifi_entry_page_visible(Some(&Popout::Power), true));
        // Hidden: the box closed or drained (OSD/drawer close_all).
        assert!(!wifi_entry_page_visible(Some(&Popout::Wifi), false));
        assert!(!wifi_entry_page_visible(None, true));
        assert!(!wifi_entry_page_visible(None, false));
    }

    #[test]
    fn a_repeat_without_its_held_key_acts_on_nothing() {
        // L12 f: a synthesized repeat after the held key was cleared must
        // not apply its text.
        assert!(!repeat_belongs_to_held_key(None, 30));
        assert!(repeat_belongs_to_held_key(Some(30), 30));
        assert!(!repeat_belongs_to_held_key(Some(30), 31));
    }

    #[test]
    fn a_queued_theme_applied_only_lands_for_its_own_generation() {
        // L10-7: an event queued while a newer intent (a manual theme or a
        // newer pick) arrived must never overwrite it. Whether the config is
        // watched no longer matters: the evaluated config is always handed
        // over, and a duplicate watcher reload is harmless.
        assert!(theme_applied_action(2, 2), "the current generation applies");
        assert!(!theme_applied_action(1, 2), "a stale queued theme is dropped");
    }

    #[test]
    fn the_launcher_owner_rebases_when_an_output_leaves() {
        // L12 g: a removed owner releases the record; a later owner shifts
        // down with its frame; an earlier one is untouched.
        assert_eq!(rebase_launcher_owner(Some(1), 1), None);
        assert_eq!(rebase_launcher_owner(Some(2), 1), Some(1));
        assert_eq!(rebase_launcher_owner(Some(0), 1), Some(0));
        assert_eq!(rebase_launcher_owner(None, 1), None);
    }
}
