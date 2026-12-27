//! oh-launcher on-demand Wayland window (F12 T4, S1–S2).
//!
//! One centered overlay layer surface with exclusive keyboard focus, drawn
//! from [`LauncherView`] into pooled shm buffers, exactly like the bar:
//! tiny-skia paints straight-alpha RGBA, a local `rgba_to_bgra` converts for
//! `ARGB8888`, the whole buffer is damaged and one frame is committed per
//! state change (on-demand — no callbacks armed, the loop sleeps between
//! events).
//!
//! [`run`] owns the whole session: it connects, maps the surface, and blocks
//! in `blocking_dispatch` until the launcher dismisses itself (Escape, a
//! launch, focus loss, or the compositor closing the layer).
//!
//! No anchor is set, so the compositor centers the surface; [`Layer::Overlay`]
//! plus [`KeyboardInteractivity::Exclusive`] keeps every key on it while it
//! is mapped. Keys reach [`crate::input`]; launching goes through
//! [`crate::launch::launch`], whose errors surface in the view's banner.

use std::path::Path;

use anyhow::Context;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{keyboard::KeyboardHandler, Capability, SeatHandler, SeatState},
    shell::{
        wlr_layer::{
            KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

use crate::catalog::Catalog;
use crate::input::{self, Action};
use crate::launch;
use crate::view::LauncherView;

/// Requested logical size; an unanchored layer surface is centered. The
/// compositor may configure a different size — the buffer always follows
/// the configure.
const LAUNCHER_WIDTH: u32 = 480;
const LAUNCHER_HEIGHT: u32 = 480;

/// Two full-width slots so one frame can be in flight while the next draws.
const POOL_SLOTS: u32 = 2;

/// Window/session state: one layer surface, one pool, one view.
struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    layer: Option<LayerSurface>,
    pool: Option<SlotPool>,
    /// Buffer dimensions the pool was built for (device pixels).
    pool_dims: (u32, u32),
    view: LauncherView,
    /// Logical surface size from the last configure.
    size: (u32, u32),
    scale: u32,
    /// Set by Escape, a successful launch, keyboard focus loss, or the
    /// compositor closing the layer; `run` breaks and returns.
    exit: bool,
    mods: input::Modifiers,
}

/// Session scale: integer override like the bar's `OH_SHELL_SCALE` (1–4),
/// otherwise 1.
fn scale_from_env() -> u32 {
    std::env::var("OH_SHELL_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|s| (1..=4).contains(s))
        .unwrap_or(1)
}

/// Maps the launcher, dispatches until it dismisses itself, and returns.
pub fn run() -> anyhow::Result<()> {
    let scale = scale_from_env();
    let conn = Connection::connect_to_env().context("failed to connect to the Wayland display")?;
    let (globals, mut event_queue) = registry_queue_init(&conn).context("registry init failed")?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor unavailable")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("wlr-layer-shell unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm unavailable")?;

    let mut view = LauncherView::new(scale as f32);
    view.set_catalog(Catalog::from_env());

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        shm,
        layer: None,
        pool: None,
        pool_dims: (0, 0),
        view,
        size: (LAUNCHER_WIDTH, LAUNCHER_HEIGHT),
        scale,
        exit: false,
        mods: input::Modifiers::default(),
    };

    // Unanchored overlay surface: the compositor centers it and, with
    // Exclusive interactivity on the Overlay layer, hands it the keyboard.
    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(
        &qh,
        surface,
        Layer::Overlay,
        Some("oh-shell-launcher"),
        None,
    );
    layer.set_size(LAUNCHER_WIDTH, LAUNCHER_HEIGHT);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.commit();
    app.layer = Some(layer);

    // Configure (and the seat's capabilities) arrive on this first roundtrip.
    event_queue
        .roundtrip(&mut app)
        .context("initial roundtrip failed")?;
    app.draw();

    loop {
        event_queue.flush().context("flush failed")?;
        if app.exit {
            break;
        }
        // Blocks until events arrive: zero wakeups while the launcher sits
        // open waiting for keys.
        event_queue
            .blocking_dispatch(&mut app)
            .context("event dispatch failed")?;
    }
    Ok(())
}

impl App {
    /// Renders the view at the current logical size and scale, then commits.
    /// Failures are reported on stderr and skip the frame; the launcher
    /// stays responsive.
    fn draw(&mut self) {
        let Some(layer) = self.layer.as_ref() else {
            return;
        };
        let (width, height) = self.size;
        if width == 0 || height == 0 {
            // No real size yet; the first configure triggers the actual draw.
            return;
        }
        let device_w = width * self.scale;
        let device_h = height * self.scale;

        // Rebuild the pool whenever the buffer geometry changes; safe because
        // draw only runs after the previous frame's buffer was replaced.
        if self.pool.is_none() || self.pool_dims != (device_w, device_h) {
            let needed = device_w as usize * device_h as usize * 4 * POOL_SLOTS as usize;
            match SlotPool::new(needed, &self.shm) {
                Ok(pool) => {
                    self.pool = Some(pool);
                    self.pool_dims = (device_w, device_h);
                }
                Err(err) => {
                    eprintln!("oh-launcher: cannot create buffer pool: {err}");
                    return;
                }
            }
        }
        let Some(pool) = self.pool.as_mut() else {
            return;
        };

        let pixmap = self.view.paint(width as f32, height as f32);
        let stride = (device_w * 4) as i32;
        let (buffer, canvas) = match pool.create_buffer(
            device_w as i32,
            device_h as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("oh-launcher: cannot create buffer: {err}");
                return;
            }
        };
        rgba_to_bgra(pixmap.data(), canvas);

        layer.wl_surface().set_buffer_scale(self.scale as i32);
        layer
            .wl_surface()
            .damage_buffer(0, 0, device_w as i32, device_h as i32);
        if let Err(err) = buffer.attach_to(layer.wl_surface()) {
            eprintln!("oh-launcher: cannot attach buffer: {err}");
            return;
        }
        layer.commit();
    }

    /// Runs the key through the input mapping and executes its action.
    fn press_key(&mut self, event: &smithay_client_toolkit::seat::keyboard::KeyEvent) {
        match input::handle_key(
            &mut self.view,
            event.keysym,
            event.utf8.as_deref(),
            self.mods,
        ) {
            Action::None => {}
            Action::Dismiss => self.exit = true,
            Action::Launch => self.launch_selected(),
        }
        self.draw();
    }

    /// Launches the selected desktop entry; an error shows in the banner and
    /// the launcher stays open.
    fn launch_selected(&mut self) {
        let Some(entry) = self.view.selected_entry() else {
            return;
        };
        match launch::launch(Path::new(&entry.desktop_path)) {
            Ok(()) => self.exit = true,
            Err(err) => {
                self.view.set_error(err.to_string());
            }
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        // Clamp like the env override: the view renders 1–4 only.
        let scale = new_factor.clamp(1, 4) as u32;
        if scale != self.scale {
            self.scale = scale;
            self.view.set_scale(scale as f32);
            self.draw();
        }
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
        // On-demand drawing: no frame callbacks are armed, so this cannot
        // fire; the loop sleeps until the next input or configure event.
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

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[smithay_client_toolkit::seat::keyboard::Keysym],
    ) {
        // Keyboard focus acquired; keys flow from here.
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        // Focus loss dismisses the launcher (spec: on-demand overlay).
        self.exit = true;
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: smithay_client_toolkit::seat::keyboard::KeyEvent,
    ) {
        self.press_key(&event);
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: smithay_client_toolkit::seat::keyboard::KeyEvent,
    ) {
        // Held keys repeat through the same mapping once a repeat source is
        // wired; today this fires only for compositors that synthesize it.
        self.press_key(&event);
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: smithay_client_toolkit::seat::keyboard::KeyEvent,
    ) {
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
        self.mods = input::Modifiers {
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
        };
    }
}

impl SeatHandler for App {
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
        // Exclusive keyboard focus is the launcher's whole interface; the
        // handle itself is dropped, events keep flowing via the queue.
        if capability == Capability::Keyboard {
            let _ = self.seat_state.get_keyboard(qh, &seat, None);
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        _capability: Capability,
    ) {
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // Follow the compositor if it sized the surface differently from the
        // request: the buffer must match the surface. Zero sizes fall back to
        // the requested geometry so a first frame is always drawable.
        let width = if configure.new_size.0 == 0 {
            LAUNCHER_WIDTH
        } else {
            configure.new_size.0
        };
        let height = if configure.new_size.1 == 0 {
            LAUNCHER_HEIGHT
        } else {
            configure.new_size.1
        };
        if self.size != (width, height) {
            self.size = (width, height);
        }
        self.draw();
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(App);

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    // OutputState stays registered so surfaces can track entered outputs
    // (native buffer scale); the launcher itself pins no output.
    registry_handlers![OutputState];
}

delegate_dispatch2!(App);

/// Converts straight-alpha RGBA pixels into the byte order wl_shm's
/// `ARGB8888` expects (little-endian BGRA). Mirrors the bar's converter;
/// the canvas may be longer than the pixmap (pool slots are padded), and
/// that padding must stay untouched.
fn rgba_to_bgra(src: &[u8], dst: &mut [u8]) {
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
    use super::rgba_to_bgra;

    #[test]
    fn rgba_to_bgra_swaps_channels_and_leaves_padding() {
        let src = [1u8, 2, 3, 4, 200, 100, 50, 255];
        let mut dst = vec![0u8; src.len() + 8];
        rgba_to_bgra(&src, &mut dst);
        assert_eq!(&dst[..8], &[3, 2, 1, 4, 50, 100, 200, 255]);
        assert!(dst[8..].iter().all(|&b| b == 0), "padding must stay zero");
    }

    #[test]
    #[should_panic]
    fn rgba_to_bgra_rejects_short_destination() {
        let src = [0u8; 8];
        let mut dst = [0u8; 4];
        rgba_to_bgra(&src, &mut dst);
    }
}
