//! oh-shell — F0 spike: layer-shell bar with damage-tracked software rendering.
//!
//! Proves the frozen stack (smithay-client-toolkit + calloop + tiny-skia +
//! cosmic-text) on a Wayland compositor: a bottom-anchored bar that renders
//! once, then re-renders only when dirty (push over poll). `--clock` enables
//! a one-second push event that dirties the bar.

mod render;

use std::num::NonZeroU32;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle};
use calloop_wayland_source::WaylandSource;
use cosmic_text::{FontSystem, SwashCache};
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

const BAR_HEIGHT: u32 = 40;
/// Two full-width slots so one frame can be in flight while the other draws.
const POOL_SLOTS: u32 = 2;
const MAX_POOL_WIDTH: u32 = 4096;

fn main() -> Result<()> {
    let clock = std::env::args().any(|a| a == "--clock");

    let conn = Connection::connect_to_env().context("failed to connect to the Wayland display")?;
    let (globals, event_queue) = registry_queue_init(&conn).context("registry init failed")?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor unavailable")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("wlr-layer-shell unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm unavailable")?;

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Top, Some("oh-shell"), None);
    layer.set_anchor(Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_size(0, BAR_HEIGHT); // width 0 = full output width
    layer.set_exclusive_zone(BAR_HEIGHT as i32);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    // Initial commit without a buffer; the compositor answers with a configure.
    layer.commit();

    let pool = SlotPool::new(
        (MAX_POOL_WIDTH * BAR_HEIGHT * 4 * POOL_SLOTS) as usize,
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
        height: BAR_HEIGHT,
        dirty: true,
        frame_pending: false,
        exit_requested: false,
        clock,
        label: String::from("oh-shell · f0 spike"),
        font_system: FontSystem::new(),
        swash: SwashCache::new(),
        qh,
    };

    let mut event_loop = EventLoop::try_new().context("failed to create calloop event loop")?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("failed to register wayland source: {e}"))?;

    if clock {
        insert_clock_timer(event_loop.handle())?;
    }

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

/// Registers the self-repeating one-second push timer used by `--clock`.
fn insert_clock_timer(handle: LoopHandle<'_, Shell>) -> Result<()> {
    handle
        .insert_source(Timer::from_duration(Duration::from_secs(1)), |_, (), state| {
            if state.clock {
                state.label = format!("oh-shell · f0 spike · {}", utc_hms());
                state.dirty = true;
                if !state.frame_pending {
                    state.draw();
                }
            }
            TimeoutAction::ToDuration(Duration::from_secs(1))
        })
        .map_err(|e| anyhow::anyhow!("failed to register clock timer: {e}"))?;
    Ok(())
}

fn utc_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_secs();
    format!("{:02}:{:02}:{:02}", (secs / 3600) % 24, (secs / 60) % 60, secs % 60)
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
    clock: bool,
    label: String,
    font_system: FontSystem,
    swash: SwashCache,
    qh: QueueHandle<Shell>,
}

impl Shell {
    /// Renders the bar into a pooled shm buffer and commits it. Arms a frame
    /// callback only in `--clock` mode; without it the surface stays quiet
    /// (zero wakeups) until something external marks it dirty again.
    fn draw(&mut self) {
        let width = self.width;
        let height = self.height;
        let stride = (width * 4) as i32;

        let (buffer, canvas) = self
            .pool
            .create_buffer(width as i32, height as i32, stride, wl_shm::Format::Argb8888)
            .expect("failed to create shm buffer");

        let mut pixmap =
            tiny_skia::Pixmap::new(width, height).expect("failed to allocate pixmap");
        render::draw_bar(
            &mut pixmap,
            &mut self.font_system,
            &mut self.swash,
            &self.label,
            render::SPIKE_COLORS,
            16,
        );
        render::rgba_to_bgra(pixmap.data(), canvas);

        self.layer.wl_surface().damage_buffer(0, 0, width as i32, height as i32);
        if self.clock {
            self.frame_pending = true;
            self.layer
                .wl_surface()
                .frame(&self.qh, FrameCallbackData(self.layer.wl_surface().clone()));
        }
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
        _output: &wl_output::WlOutput,
    ) {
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
