//! oh-shell — F0 spike: quickshell-replica bar with damage-tracked software
//! rendering.
//!
//! Visual target: the user's running quickshell config — transparent top bar,
//! centered islands (workspaces | focused app | hora·fecha) in Tokyo Night.
//! Data is pushed the same way quickshell does it: `niri msg --json
//! event-stream` in a child process triggers re-queries; the clock refreshes
//! on a 10s cadence. No polling loops, no app-name text on the bar.

mod config;
mod icons;
mod layout;
mod menu;
mod notifications;
mod render;

mod raster;
mod theme;
mod tray;
mod watch;

use std::io::{BufRead, BufReader};
use std::num::NonZeroU32;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use calloop::channel::{channel, Event, Sender};
use calloop::timer::{TimeoutAction, Timer};
use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use chrono::{Datelike, Local};
use serde::Deserialize;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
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
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, Proxy, QueueHandle,
};

/// Left mouse button (linux input-event-codes).
const BTN_LEFT: u32 = 0x110;

/// Two full-width slots so one frame can be in flight while the other draws.
const POOL_SLOTS: u32 = 2;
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

/// The embedded default document.
fn default_document() -> config::Document {
    theme::default_document().expect("embedded default config parses")
}

fn default_config_pair() -> (config::Document, theme::NotificationsConfig) {
    theme::parse_source(theme::DEFAULT_CONFIG).expect("embedded default config parses")
}

/// Parses an already-read config source, falling back to the default on any
/// parse error: a user file must never take the bar down.
fn document_from_source(
    source: Option<&str>,
) -> (config::Document, theme::NotificationsConfig) {
    let Some(source) = source else {
        return default_config_pair();
    };
    match theme::parse_source(source) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("oh-shell: invalid config: {err}; using the built-in config");
            default_config_pair()
        }
    }
}

fn default_bar_config() -> render::BarConfig {
    let (document, notifications) = default_config_pair();
    let mut config =
        render::BarConfig::new(document).expect("the embedded default config resolves");
    config.theme.notifications = notifications;
    config
}

/// Resolves the bar config from `OH_SHELL_CONFIG` when set, else the
/// embedded default. Broken files (unreadable, invalid TOML, bad theme or
/// module parameters) warn on stderr and fall back instead of failing.
fn load_bar_config() -> render::BarConfig {
    let source = match std::env::var("OH_SHELL_CONFIG") {
        Ok(path) => match std::fs::read_to_string(&path) {
            Ok(source) => Some(source),
            Err(err) => {
                eprintln!("oh-shell: cannot read {path}: {err}; using the built-in config");
                None
            }
        },
        Err(_) => None,
    };
    let (document, notifications) = document_from_source(source.as_deref());

    let mut config = match render::BarConfig::new(document) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("oh-shell: invalid theme: {err}; using the built-in config");
            return default_bar_config();
        }
    };
    config.theme.notifications = notifications;
    if let Err(err) = layout::ModuleSet::from_document(&config.document) {
        eprintln!("oh-shell: invalid modules: {err}; using the built-in config");
        return default_bar_config();
    }
    config
}

fn main() -> Result<()> {
    let scale: u32 = std::env::var("OH_SHELL_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|s| (1..=4).contains(s))
        .unwrap_or(DEFAULT_SCALE);

    // One parse of the config at startup; the draw path consumes the same
    // document and theme for every frame.
    let bar_config = load_bar_config();
    let bar_height = bar_config.theme.bar_height;

    let conn = Connection::connect_to_env().context("failed to connect to the Wayland display")?;
    let (globals, mut event_queue) = registry_queue_init(&conn).context("registry init failed")?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor unavailable")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("wlr-layer-shell unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm unavailable")?;

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Top, Some("oh-shell"), None);
    // Placeholder: created uncommitted so outputs can be discovered below;
    // the real layer surface replaces it once a target output is chosen.

    let pool = SlotPool::new(
        (MAX_POOL_WIDTH * render::BAR_HEIGHT * 4 * POOL_SLOTS * scale) as usize,
        &shm,
    )
    .context("failed to create shm pool")?;

    let mut state = Shell {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        layer,
        width: 1,
        height: bar_height,
        scale,
        dirty: true,
        frame_pending: false,
        exit_requested: false,
        bar_output: None,
        workspaces: Vec::new(),
        focused_app: String::new(),
        time_text: String::new(),
        date_text: String::new(),
        engine: render::TextEngine::new(),
        bar_config,
        qh: qh.clone(),
        seat_state: SeatState::new(&globals, &qh),
        pointer: None,
        pointer_pos: (0.0, 0.0),
        popup_open: false,
        brightness: 100.0,
        brightness_pending: false,
        slider_drag: false,
        pressed_button: None,
        hover_hora: false,
        hover_button: None,
        last_focus: None,
        layout: None,
        tray_items: Vec::new(),
        tray_activator: spawn_tray_activator(),
        banner_layer: None,
        banner_pool: None,
        banner: None,
        banner_configured: None,
        notification_commands: None,
    };

    // Discover outputs first so the bar can be pinned to one screen
    // (the quickshell config pins itself to DP-2; we take OH_SHELL_OUTPUT).
    event_queue.roundtrip(&mut state).context("initial roundtrip failed")?;
    let wanted = std::env::var("OH_SHELL_OUTPUT").ok();
    let chosen: Option<wl_output::WlOutput> = match wanted.as_deref() {
        Some(name) => state
            .output_state
            .outputs()
            .find(|o| state.output_state.info(o).and_then(|i| i.name).as_deref() == Some(name))
            .or_else(|| state.output_state.outputs().next()),
        None => None, // compositor's choice
    };
    if let Some(out) = chosen.as_ref() {
        let name = state.output_state.info(out).and_then(|i| i.name);
        eprintln!("bar output: {}", name.unwrap_or_default());
    }

    let real_surface = compositor.create_surface(&qh);
    let real_layer = layer_shell.create_layer_surface(
        &qh,
        real_surface,
        Layer::Top,
        Some("oh-shell"),
        chosen.as_ref(),
    );
    real_layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
    let initial_h = if std::env::var("OH_SHELL_TEST_POPUP").is_ok() {
        render::BAR_HEIGHT_POPUP
    } else {
        bar_height
    };
    real_layer.set_size(0, initial_h); // width 0 = full output width
    real_layer.set_exclusive_zone(bar_height as i32);
    real_layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    // Initial commit without a buffer; the compositor answers with a configure.
    real_layer.commit();
    state.layer = real_layer; // drops the uncommitted placeholder

    // Notification banner: a second, simpler layer surface, created only when
    // the opt-in gate is on. It stays uncommitted until a notification arrives.
    if state.bar_config.theme.notifications.enabled {
        let banner_surface = compositor.create_surface(&qh);
        let banner_layer = layer_shell.create_layer_surface(
            &qh,
            banner_surface,
            Layer::Top,
            Some("oh-shell-notification"),
            chosen.as_ref(),
        );
        banner_layer.set_anchor(Anchor::TOP | Anchor::RIGHT);
        banner_layer.set_margin(8, 8, 8, 8);
        banner_layer.set_exclusive_zone(-1);
        banner_layer.set_keyboard_interactivity(KeyboardInteractivity::None);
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

    // Initial data load, like quickshell's triggeredOnStart handlers.
    if std::env::var("OH_SHELL_TEST_POPUP").is_ok() {
        state.popup_open = true;
    }
    refresh_niri_state(&mut state);
    update_clock(&mut state);

    let mut event_loop = EventLoop::try_new().context("failed to create calloop event loop")?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("failed to register wayland source: {e}"))?;

    // Push feed: any niri event re-queries workspaces + focused window.
    let (feed_tx, feed_rx) = channel::<FeedMsg>();
    spawn_event_stream(feed_tx.clone())?;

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

    // Notification daemon: the D-Bus service only starts when the gate is on.
    if state.bar_config.theme.notifications.enabled {
        let (notification_tx, notification_rx) = channel::<notifications::NotificationEvent>();
        state.notification_commands = Some(notifications::spawn(notification_tx));
        event_loop
            .handle()
            .insert_source(notification_rx, |event, (), state| {
                if let Event::Msg(notification) = event {
                    state.handle_notification_event(notification);
                }
            })
            .map_err(|e| anyhow::anyhow!("failed to register notification feed: {e}"))?;
    }

    event_loop
        .handle()
        .insert_source(feed_rx, |event, (), state| match event {
            Event::Msg(FeedMsg::NiriEvent) => refresh_niri_state(state),
            Event::Msg(FeedMsg::TrayEvent(tray_event)) => state.handle_tray_event(tray_event),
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

    // Brightness debounce: 500ms after the last change, apply via gammastep.
    event_loop
        .handle()
        .insert_source(Timer::from_duration(Duration::from_millis(500)), |_, (), state| {
            if state.brightness_pending {
                state.brightness_pending = false;
                spawn_brightness(state.brightness);
            }
            TimeoutAction::ToDuration(Duration::from_millis(500))
        })
        .map_err(|e| anyhow::anyhow!("failed to register brightness timer: {e}"))?;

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

/// Long-running `niri msg --json event-stream`; every compositor event is a
/// push telling the bar that state may have changed.
fn spawn_event_stream(tx: Sender<FeedMsg>) -> Result<()> {
    let mut child = Command::new("niri")
        .args(["msg", "--json", "event-stream"])
        .stdout(Stdio::piped())
        .spawn()
        .context("failed to spawn niri event-stream")?;
    std::thread::spawn(move || {
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if line.is_err() {
                    break;
                }
                if tx.send(FeedMsg::NiriEvent).is_err() {
                    break; // bar closed; niri will see EOF and exit
                }
            }
        }
        let _ = tx.send(FeedMsg::EventStreamEnded);
    });
    Ok(())
}

#[derive(Debug)]
enum FeedMsg {
    NiriEvent,
    EventStreamEnded,
    TrayEvent(tray::TrayEvent),
}

/// One left-click on a tray icon, routed to the activation worker.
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

#[derive(Deserialize)]
struct NiriWorkspace {
    #[serde(default)]
    idx: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    output: String,
    #[serde(default, rename = "is_focused")]
    focused: bool,
}

#[derive(Deserialize)]
struct NiriFocusedWindow {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    app_id: Option<String>,
}

/// Re-queries workspaces and the focused window from niri IPC (synchronous,
/// like quickshell's collectors; niri IPC answers in a few ms).
fn refresh_niri_state(state: &mut Shell) {
    if let Ok(output) = Command::new("niri").args(["msg", "--json", "workspaces"]).output() {
        if let Ok(mut list) = serde_json::from_slice::<Vec<NiriWorkspace>>(&output.stdout) {
            // niri reports workspaces in creation order; the bar shows them
            // by index like the quickshell config did (slice().sort).
            list.sort_by_key(|ws| ws.idx);
            state.workspaces = list;
        }
    }
    if let Ok(output) = Command::new("niri").args(["msg", "--json", "focused-window"]).output() {
        // `niri msg` answers `null` when no window is focused: like the
        // quickshell config, an absent window must CLEAR the island, not keep
        // the previous app name (stale text drawn over the bar).
        match serde_json::from_slice::<Option<NiriFocusedWindow>>(&output.stdout) {
            Ok(Some(win)) => {
                state.focused_app = win.app_id.unwrap_or_default();
                // Focus change closes the popout (quickshell behavior).
                if win.id != state.last_focus {
                    if state.last_focus.is_some() && state.popup_open {
                        state.set_popup_open(false);
                    }
                    state.last_focus = win.id;
                }
            }
            Ok(None) => {
                state.focused_app = String::new();
                if state.last_focus.is_some() && state.popup_open {
                    state.set_popup_open(false);
                }
                state.last_focus = None;
            }
            Err(_) => {}
        }
    }
    state.dirty = true;
    if !state.frame_pending {
        state.draw();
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
    state.time_text = now.format("%H:%M").to_string();
    state.date_text = date_text;
    state.dirty = true;
    if !state.frame_pending {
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

/// Power actions, button order: logout, moon, reboot, power (shell.qml).
fn run_power_action(i: usize) {
    let spawned = match i {
        0 => Command::new("niri").args(["msg", "action", "quit"]).spawn(),
        1 => Command::new("systemctl").arg("suspend").spawn(),
        2 => Command::new("systemctl").arg("reboot").spawn(),
        _ => Command::new("systemctl").arg("poweroff").spawn(),
    };
    if let Err(e) = spawned {
        eprintln!("power action failed: {e}");
    }
}

/// Brightness via the user's exact gammastep pattern (shell.qml
/// brightDebounce): kill the previous resident daemon, start a new one.
fn spawn_brightness(value: f32) {
    let v = format!("{:.2}", value / 100.0);
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "pkill gammastep 2>/dev/null; setsid gammastep -b {v}:{v} -t 6500:6500 -l -34.61:-58.38 >/dev/null 2>&1 < /dev/null &"
        ))
        .spawn();
}

struct Shell {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    layer: LayerSurface,

    width: u32,
    height: u32,
    /// A draw is owed to the compositor.
    dirty: bool,
    /// A wl_callback frame request is waiting for the compositor's answer.
    frame_pending: bool,
    /// The compositor closed the layer surface; the loop should exit.
    exit_requested: bool,

    bar_output: Option<String>,
    workspaces: Vec<NiriWorkspace>,
    focused_app: String,
    time_text: String,
    date_text: String,
    engine: render::TextEngine,
    /// Parsed config + resolved theme used by the draw path.
    bar_config: render::BarConfig,
    scale: u32,
    qh: QueueHandle<Shell>,

    // Pointer + popout state (T9-T11).
    seat_state: SeatState,
    pointer: Option<wl_pointer::WlPointer>,
    /// Last known pointer position in logical surface coords.
    pointer_pos: (f32, f32),
    popup_open: bool,
    brightness: f32,
    /// Set when brightness changed; the 500ms debounce timer spawns gammastep.
    brightness_pending: bool,
    slider_drag: bool,
    pressed_button: Option<usize>,
    hover_hora: bool,
    hover_button: Option<usize>,
    /// Last focused window id (niri), for close-on-focus-change.
    last_focus: Option<u64>,
    /// Hit-test layout of the frame currently on screen.
    layout: Option<render::BarLayout>,
    /// Live SNI tray items, in display order.
    tray_items: Vec<tray::TrayItem>,
    /// Request channel of the tray-activation worker (D-Bus off the loop).
    tray_activator: std::sync::mpsc::Sender<ActivateRequest>,

    // Notification banner (only when `[notifications] enabled = true`).
    banner_layer: Option<LayerSurface>,
    banner_pool: Option<SlotPool>,
    banner: Option<BannerState>,
    /// Size the banner surface last configured, so size changes reconfigure
    /// while same-size notifications can redraw directly.
    banner_configured: Option<(u32, u32)>,
    /// Command channel to the notification D-Bus worker.
    notification_commands: Option<std::sync::mpsc::Sender<notifications::Command>>,
}

/// The notification currently displayed by the banner surface.
#[derive(Clone)]
struct BannerState {
    notification: notifications::Notification,
    size: (u32, u32),
}

impl Shell {
    fn model(&self) -> render::BarModel {
        let local: Vec<render::WsChip> = self
            .workspaces
            .iter()
            .filter(|ws| self.bar_output.as_deref().is_none_or(|o| ws.output == o))
            .map(|ws| render::WsChip {
                label: ws.name.clone().unwrap_or_else(|| ws.idx.to_string()),
                focused: ws.focused,
            })
            .collect();
        render::BarModel {
            workspaces: local,
            focused_app: pretty_app(&self.focused_app),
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
        }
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
        self.dirty = true;
        if !self.frame_pending {
            self.draw();
        }
    }

    /// Applies one notification event (push-driven from the D-Bus worker).
    fn handle_notification_event(&mut self, event: notifications::NotificationEvent) {
        match event {
            notifications::NotificationEvent::Show(notification) => {
                self.show_banner(notification)
            }
            notifications::NotificationEvent::Hide(id) => {
                if self.banner.as_ref().is_some_and(|b| b.notification.id == id) {
                    self.hide_banner();
                }
            }
        }
    }

    /// Shows (or replaces) the banner. The surface is committed only when its
    /// size changes; a same-size replacement just draws a new buffer.
    fn show_banner(&mut self, notification: notifications::Notification) {
        if self.banner_layer.is_none() {
            return;
        }
        let layout = render::banner_layout(
            &mut self.engine,
            &notification,
            &self.bar_config.theme,
        );
        let size = (layout.width, layout.height);
        self.banner = Some(BannerState { notification, size });

        let reconfigure = self.banner_configured != Some(size);
        if let Some(layer) = &self.banner_layer {
            layer.set_size(size.0, size.1);
            if reconfigure {
                layer.commit();
            }
        }
        if !reconfigure {
            self.draw_banner();
        }
    }

    /// Unmaps the banner (null buffer) and forgets the displayed notification.
    fn hide_banner(&mut self) {
        if let Some(layer) = &self.banner_layer {
            layer.wl_surface().attach(None, 0, 0);
            layer.commit();
        }
        self.banner = None;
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
        let mut pixmap = match tiny_skia::Pixmap::new(width, height) {
            Some(pixmap) => pixmap,
            None => return,
        };
        render::draw_banner(
            &mut pixmap,
            &mut self.engine,
            &banner.notification,
            &self.bar_config.theme,
            scale as f32,
        );
        render::rgba_to_bgra(pixmap.data(), canvas);

        layer.wl_surface().set_buffer_scale(scale as i32);
        layer
            .wl_surface()
            .damage_buffer(0, 0, width as i32, height as i32);
        if let Err(err) = buffer.attach_to(layer.wl_surface()) {
            eprintln!("oh-shell notifications: cannot attach banner buffer: {err}");
            return;
        }
        layer.commit();
    }

    /// Renders the bar into a pooled shm buffer and commits it. Arms a frame
    /// callback; when the compositor answers and nothing is dirty, the loop
    /// goes quiet again (zero wakeups between pushes).
    fn draw(&mut self) {
        if self.width <= 1 {
            // No real size yet; the first configure triggers the actual draw.
            self.dirty = true;
            return;
        }
        let scale = self.scale;
        let width = self.width * scale; // buffer pixels
        let height = self.height * scale;
        let stride = (width * 4) as i32;

        let model = self.model();
        let (buffer, canvas) = self
            .pool
            .create_buffer(width as i32, height as i32, stride, wl_shm::Format::Argb8888)
            .expect("failed to create shm buffer");

        let mut pixmap =
            tiny_skia::Pixmap::new(width, height).expect("failed to allocate pixmap");
        let layout = render::draw_bar(
            &mut pixmap,
            &mut self.engine,
            &model,
            &self.bar_config,
            scale as f32,
        );
        self.layout = Some(layout);
        render::rgba_to_bgra(pixmap.data(), canvas);

        // Spike debug: OH_SHELL_DUMP=/path.png saves the raw render and exits.
        if let Ok(path) = std::env::var("OH_SHELL_DUMP") {
            let png = pixmap.encode_png().expect("failed to encode debug dump");
            std::fs::write(&path, png).expect("failed to save debug dump");
            std::process::exit(0);
        }

        self.layer
            .wl_surface()
            .set_buffer_scale(scale as i32);
        self.layer.wl_surface().damage_buffer(0, 0, width as i32, height as i32);
        self.frame_pending = true;
        self.layer
            .wl_surface()
            .frame(&self.qh, FrameCallbackData(self.layer.wl_surface().clone()));
        buffer
            .attach_to(self.layer.wl_surface())
            .expect("failed to attach buffer");
        self.layer.commit();
        self.dirty = false;
    }

    /// Toggles the control-center popout; the layer surface reconfigures to
    /// 166px (exclusiveZone stays 40 so tiled windows never jump).
    fn set_popup_open(&mut self, open: bool) {
        if self.popup_open == open {
            return;
        }
        self.popup_open = open;
        self.hover_button = None;
        let h = if open { render::BAR_HEIGHT_POPUP } else { render::BAR_HEIGHT };
        self.layer.set_size(0, h);
        self.layer.commit();
    }

    fn handle_move(&mut self, x: f32, y: f32) {
        self.pointer_pos = (x, y);
        let Some(layout) = self.layout.clone() else { return };

        if self.slider_drag {
            if let Some(popup) = &layout.popup {
                let v = popup.slider_value_at(x);
                if v != self.brightness {
                    self.brightness = v;
                    self.brightness_pending = true;
                    self.dirty = true;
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
            self.dirty = true;
        }
        if self.dirty && !self.frame_pending {
            self.draw();
        }
    }

    fn handle_press(&mut self) {
        let (x, y) = self.pointer_pos;
        let Some(layout) = self.layout.clone() else { return };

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
                    let v = popup.slider_value_at(x);
                    if v != self.brightness {
                        self.brightness = v;
                        self.brightness_pending = true;
                        self.dirty = true;
                        if !self.frame_pending {
                            self.draw();
                        }
                    }
                    return;
                }
                // Inside the popout: consumed, nothing closes.
                if render::rect_contains(popup.rect, x, y) {
                    return;
                }
            }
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
        if render::rect_contains(layout.ws_pill, x, y)
            || layout.app_pill.is_some_and(|r| render::rect_contains(r, x, y))
        {
            return; // islands consume clicks (no actions yet)
        }
        // Bar strip outside any island: the click-catcher closes the popout.
        if self.popup_open {
            self.set_popup_open(false);
        }
    }

    fn handle_release(&mut self) {
        if self.slider_drag {
            self.slider_drag = false;
            self.brightness_pending = true; // trailing gammastep spawn
            return;
        }
        if let Some(i) = self.pressed_button.take() {
            let (x, y) = self.pointer_pos;
            let still_inside = self
                .layout
                .as_ref()
                .and_then(|l| l.popup.as_ref())
                .is_some_and(|p| p.button_at(x, y) == Some(i));
            if still_inside {
                run_power_action(i);
            }
        }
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
        self.frame_pending = false;
        if self.dirty {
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
        self.bar_output = self.output_state.info(output).and_then(|info| info.name);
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
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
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
            if event.surface.id() != self.layer.wl_surface().id() {
                continue;
            }
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.handle_move(event.position.0 as f32, event.position.1 as f32);
                }
                PointerEventKind::Press { button, .. } => {
                    if button == BTN_LEFT {
                        self.handle_press();
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    if button == BTN_LEFT {
                        self.handle_release();
                    }
                }
                PointerEventKind::Leave { .. } => {
                    if self.hover_hora || self.hover_button.is_some() {
                        self.hover_hora = false;
                        self.hover_button = None;
                        self.dirty = true;
                        if !self.frame_pending {
                            self.draw();
                        }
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

    fn new_output(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
    fn update_output(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
}

impl LayerShellHandler for Shell {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.banner_layer.as_ref() == Some(layer) {
            self.banner_layer = None;
            self.banner = None;
            self.banner_configured = None;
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
        if self.banner_layer.as_ref() == Some(layer) {
            let fallback = self.banner.as_ref().map(|banner| banner.size).unwrap_or((1, 1));
            let width = NonZeroU32::new(configure.new_size.0)
                .map_or(fallback.0, NonZeroU32::get);
            let height = NonZeroU32::new(configure.new_size.1)
                .map_or(fallback.1, NonZeroU32::get);
            self.banner_configured = Some((width, height));
            if let Some(banner) = &mut self.banner {
                banner.size = (width, height);
            }
            self.draw_banner();
            return;
        }
        self.width = NonZeroU32::new(configure.new_size.0).map_or(self.width, NonZeroU32::get);
        self.height = NonZeroU32::new(configure.new_size.1).map_or(self.height, NonZeroU32::get);
        self.dirty = true;
        if !self.frame_pending {
            self.draw();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broken_config_source_falls_back_to_the_default_document() {
        let (document, notifications) = document_from_source(Some("[tokens]\nbg = "));
        assert_eq!(document, default_document());
        assert!(!notifications.enabled);
    }

    #[test]
    fn valid_config_source_is_used() {
        let (document, _) = document_from_source(Some("[tokens]\nbg = \"#000000\"\n"));
        let ctx = document.eval_context().expect("tokens resolve");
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
        let (_, notifications) = document_from_source(Some(
            "[notifications]\nenabled = true\n\n[tokens]\nbg = \"#000000\"\n",
        ));
        assert!(notifications.enabled);
        let (_, notifications) = document_from_source(Some("[notifications]\nenabled = false\n"));
        assert!(!notifications.enabled);
    }
}
