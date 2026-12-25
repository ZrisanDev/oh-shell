//! oh-shell — F0 spike: quickshell-replica bar with damage-tracked software
//! rendering.
//!
//! Visual target: the user's running quickshell config — transparent top bar,
//! centered islands (workspaces | focused app | hora·fecha) in Tokyo Night.
//! Data is pushed the same way quickshell does it: `niri msg --json
//! event-stream` in a child process triggers re-queries; the clock refreshes
//! on a 10s cadence. No polling loops, no app-name text on the bar.

mod render;

mod raster;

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
    protocol::{wl_output, wl_shm, wl_surface},
    Connection, QueueHandle,
};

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

fn main() -> Result<()> {
    let scale: u32 = std::env::var("OH_SHELL_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|s| (1..=4).contains(s))
        .unwrap_or(DEFAULT_SCALE);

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
        height: render::BAR_HEIGHT,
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
        qh: qh.clone(),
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
    real_layer.set_size(0, render::BAR_HEIGHT); // width 0 = full output width
    real_layer.set_exclusive_zone(render::BAR_HEIGHT as i32);
    real_layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    // Initial commit without a buffer; the compositor answers with a configure.
    real_layer.commit();
    state.layer = real_layer; // drops the uncommitted placeholder

    // Initial data load, like quickshell's triggeredOnStart handlers.
    refresh_niri_state(&mut state);
    update_clock(&mut state);

    let mut event_loop = EventLoop::try_new().context("failed to create calloop event loop")?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("failed to register wayland source: {e}"))?;

    // Push feed: any niri event re-queries workspaces + focused window.
    let (feed_tx, feed_rx) = channel::<FeedMsg>();
    spawn_event_stream(feed_tx.clone())?;
    event_loop
        .handle()
        .insert_source(feed_rx, |event, (), state| match event {
            Event::Msg(FeedMsg::NiriEvent) => refresh_niri_state(state),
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
    app_id: Option<String>,
}

/// Re-queries workspaces and the focused window from niri IPC (synchronous,
/// like quickshell's collectors; niri IPC answers in a few ms).
fn refresh_niri_state(state: &mut Shell) {
    if let Ok(output) = Command::new("niri").args(["msg", "--json", "workspaces"]).output() {
        if let Ok(list) = serde_json::from_slice::<Vec<NiriWorkspace>>(&output.stdout) {
            state.workspaces = list;
        }
    }
    if let Ok(output) = Command::new("niri").args(["msg", "--json", "focused-window"]).output() {
        // `niri msg` answers `null` when no window is focused: like the
        // quickshell config, an absent window must CLEAR the island, not keep
        // the previous app name (stale text drawn over the bar).
        match serde_json::from_slice::<Option<NiriFocusedWindow>>(&output.stdout) {
            Ok(Some(win)) => state.focused_app = win.app_id.unwrap_or_default(),
            Ok(None) => state.focused_app = String::new(),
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
    scale: u32,
    qh: QueueHandle<Shell>,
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
        }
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
        render::draw_bar(
            &mut pixmap,
            &mut self.engine,
            &model,
            render::TOKYO_NIGHT,
            scale as f32,
        );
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

impl OutputHandler for Shell {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
    fn update_output(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
}

impl LayerShellHandler for Shell {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.exit_requested = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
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
