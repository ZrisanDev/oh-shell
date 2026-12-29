//! F17 T6 S5 probe: the desktop settings sheet's open→close→open layer
//! handshake against a REAL compositor (niri/smithay layer shell).
//!
//! The close parks the sheet (1×1 + null-buffer commit); the reopen
//! re-requests the panel size and waits for a matching configure before
//! drawing (`settings_draw_size`, L8 S3 #4). This probe drives the exact
//! wire sequence standalone and prints every configure it receives, so
//! the compositor's answer to a reused unmapped sheet is observable
//! without clicking the real shell.
//!
//! Needs an ISOLATED nested/headless compositor socket — never a desktop
//! session:
//!
//! ```sh
//! WAYLAND_DISPLAY=<probe-socket> \
//!   cargo test --test settings_sheet_remap -- --ignored --nocapture
//! ```

use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    output::{OutputHandler, OutputState},
    delegate_dispatch2, delegate_registry,
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    Connection, QueueHandle,
    protocol::{wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_surface},
};

/// The panel size the sheet would request.
const PANEL: (u32, u32) = (400, 560);

struct Probe {
    registry: RegistryState,
    output_state: OutputState,
    /// A second wl_shm binding for SCTK's dispatch path; the pool uses
    /// the function-local one (slot buffers never route through here).
    shm_state: Option<Shm>,
    /// Every configure's (width, height) in arrival order.
    configures: Vec<(u32, u32)>,
}

impl OutputHandler for Probe {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_output::WlOutput,
    ) {
    }
}

impl ProvidesRegistryState for Probe {
    registry_handlers!();
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
}

impl ShmHandler for Probe {
    fn shm_state(&mut self) -> &mut Shm {
        self.shm_state.as_mut().unwrap()
    }
}

impl CompositorHandler for Probe {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for Probe {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {}

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        self.configures.push(configure.new_size);
        println!("configure {:?}", configure.new_size);
    }
}

delegate_registry!(Probe);
delegate_dispatch2!(Probe);

#[test]
#[ignore = "drives a live compositor: WAYLAND_DISPLAY must point at an isolated nested/headless socket, never a desktop session"]
fn the_settings_sheet_reopen_handshake_survives_a_close() {
    let conn = Connection::connect_to_env().expect("WAYLAND_DISPLAY must point at the probe compositor");
    let (globals, mut event_queue) = wayland_client::globals::registry_queue_init(&conn).expect("registry init");
    let qh = event_queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm");
    let layer_shell = LayerShell::bind(&globals, &qh).expect("wlr-layer-shell");
    let mut state = Probe {
        registry: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm_state: Some(Shm::bind(&globals, &qh).expect("wl_shm (dispatch)")),
        configures: Vec::new(),
    };

    let surface = compositor.create_surface(&qh);
    let layer: LayerSurface = layer_shell.create_layer_surface(
        &qh,
        surface.clone(),
        Layer::Top,
        Some("oh-shell-settings"),
        None,
    );

    // --- open #1: the ensure_settings_surface sequence ---
    layer.set_anchor(Anchor::TOP);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_exclusive_zone(-1);
    layer.set_margin(12, 0, 0, 100);
    layer.set_size(PANEL.0, PANEL.1);
    layer.commit(); // the initial commit: the compositor answers with a configure

    // The mapping buffer exists before the event phases: no proxy setup
    // borrows the state while it dispatches.
    let mut pool = SlotPool::new((PANEL.0 * PANEL.1 * 4) as usize, &shm).expect("pool");
    let (buffer, canvas) = pool
        .create_buffer(
            PANEL.0 as i32,
            PANEL.1 as i32,
            (PANEL.0 * 4) as i32,
            wl_shm::Format::Argb8888,
        )
        .expect("buffer");
    for px in canvas.chunks_exact_mut(4) {
        px.copy_from_slice(&[40, 40, 40, 255]);
    }
    println!("=== open #1: waiting for configure {:?}", PANEL);
    drain(&conn, &mut event_queue, &mut state, Duration::from_secs(2));
    assert!(
        state.configures.contains(&PANEL),
        "open #1 never received configure {:?}; got {:?}",
        PANEL,
        state.configures
    );

    // --- map: the draw_desktop_settings sequence (buffer attach + commit) ---
    let mut pool = SlotPool::new((PANEL.0 * PANEL.1 * 4) as usize, &shm).expect("pool");
    let (buffer, canvas) = pool
        .create_buffer(
            PANEL.0 as i32,
            PANEL.1 as i32,
            (PANEL.0 * 4) as i32,
            wl_shm::Format::Argb8888,
        )
        .expect("buffer");
    drop(shm);
    for px in canvas.chunks_exact_mut(4) {
        px.copy_from_slice(&[40, 40, 40, 255]);
    }
    surface.set_buffer_scale(1);
    buffer.attach_to(&surface).expect("attach");
    layer.commit();
    event_queue.roundtrip(&mut state).expect("map roundtrip");
    println!("=== mapped (open #1 drew) ===");
    drain(&conn, &mut event_queue, &mut state, Duration::from_millis(300));

    // --- close: the close_desktop_settings sequence ---
    layer.set_size(1, 1);
    surface.attach(None, 0, 0);
    layer.commit();
    println!("=== close: parked 1x1 + null commit ===");
    drain(&conn, &mut event_queue, &mut state, Duration::from_millis(500));
    let configures_at_close = state.configures.clone();
    println!("configures so far: {:?}", configures_at_close);

    // --- reopen #2: the ensure_settings_surface reuse path (bare resize) ---
    println!("=== reopen #2 (bare resize): waiting for configure {:?}", PANEL);
    layer.set_anchor(Anchor::TOP);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_exclusive_zone(-1);
    layer.set_margin(12, 0, 0, 100);
    layer.set_size(PANEL.0, PANEL.1);
    layer.commit();
    drain(&conn, &mut event_queue, &mut state, Duration::from_secs(3));
    let bare_len = state.configures.len() - configures_at_close.len();
    let bare: Vec<(u32, u32)> = state.configures[configures_at_close.len()..].to_vec();
    let bare_got = bare.contains(&PANEL);
    println!(
        "reopen #2 (bare resize) configures: {:?} -> {}",
        bare,
        if bare_got { "GOT the panel configure" } else { "NO panel configure" }
    );

    if !bare_got {
        // --- reopen #3: the parent-hint fix (fresh null commit first) ---
        println!("=== reopen #3 (fresh null commit first): waiting for configure {:?}", PANEL);
        surface.attach(None, 0, 0);
        layer.commit();
        event_queue.roundtrip(&mut state).expect("null commit roundtrip");
        layer.set_size(PANEL.0, PANEL.1);
        layer.commit();
        drain(&conn, &mut event_queue, &mut state, Duration::from_secs(3));
        let fresh: Vec<(u32, u32)> = state.configures[configures_at_close.len() + bare_len..].to_vec();
        let fresh_got = fresh.contains(&PANEL);
        println!(
            "reopen #3 (fresh null commit) configures: {:?} -> {}",
            fresh,
            if fresh_got { "GOT the panel configure" } else { "NO panel configure" }
        );
        println!(
            "VERDICT: bare resize = {}, fresh null commit = {}",
            if bare_got { "works" } else { "DEAD (no configure)" },
            if fresh_got { "re-arms the handshake" } else { "also dead" }
        );
    } else {
        println!("VERDICT: bare resize already re-arms the configure handshake on this compositor");
    }
}

/// Dispatches until `timeout` elapses, flushing between iterations.
fn drain(
    conn: &Connection,
    queue: &mut wayland_client::EventQueue<Probe>,
    state: &mut Probe,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        conn.flush().ok();
        if queue.roundtrip(state).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
