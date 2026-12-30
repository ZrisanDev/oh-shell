//! `oh-pointer` — test driver for a headless/Wayland seat (F17 T23 S27).
//!
//! A scripted virtual pointer over `zwlr_virtual_pointer_manager_v1`, so a
//! measurement run can move a REAL pointer across a headless sway (no
//! libinput devices needed): `oh-pointer set 30 880` warps to an absolute
//! output position (1920x1080 extents), `click` presses and releases the
//! left button, `sleep <ms>` waits. The extent pair is fixed at the
//! measurement preset (1920x1080); the driver exits when the argument list
//! is exhausted.
//!
//! Usage: `oh-pointer set X Y [sleep 40] set X2 Y2 [sleep 40] ... [click]`
//! `WAYLAND_DISPLAY`/`XDG_RUNTIME_DIR` select the compositor.

use std::time::{Duration, Instant};

use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{
    protocol::{wl_pointer, wl_shm},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

const EXTENTS: (u32, u32) = (1920, 1080);

#[derive(Default)]
struct Driver;

impl Dispatch<wl_registry::WlRegistry, wayland_client::globals::GlobalListContents> for Driver {
    fn event(
        _state: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &wayland_client::globals::GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for Driver {
    fn event(
        _state: &mut Self,
        _: &ZwlrVirtualPointerManagerV1,
        _: <ZwlrVirtualPointerManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for Driver {
    fn event(
        _state: &mut Self,
        _: &ZwlrVirtualPointerV1,
        _: <ZwlrVirtualPointerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Driver {
    fn event(
        _state: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Driver {
    fn event(
        _state: &mut Self,
        _: &wl_pointer::WlPointer,
        _: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for Driver {
    fn event(
        _state: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let conn = Connection::connect_to_env().expect("connect to the compositor");
    let (globals, mut queue) =
        wayland_client::globals::registry_queue_init::<Driver>(&conn).expect("registry init");
    let qh = queue.handle();
    let manager: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .expect("zwlr_virtual_pointer_manager_v1 not advertised");
    let pointer = manager.create_virtual_pointer(None, &qh, ());
    let mut time: u32 = 0;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "set" if i + 2 < args.len() => {
                let x: u32 = args[i + 1].parse().expect("x");
                let y: u32 = args[i + 2].parse().expect("y");
                pointer.motion_absolute(time, x, y, EXTENTS.0, EXTENTS.1);
                pointer.frame();
                time = time.wrapping_add(10);
                i += 3;
            }
            "move" if i + 2 < args.len() => {
                let dx: i32 = args[i + 1].parse().expect("dx");
                let dy: i32 = args[i + 2].parse().expect("dy");
                pointer.motion(time, f64::from(dx), f64::from(dy));
                pointer.frame();
                time = time.wrapping_add(10);
                i += 3;
            }
            "click" => {
                pointer.button(time, 0x110, wl_pointer::ButtonState::Pressed);
                pointer.frame();
                time = time.wrapping_add(10);
                pointer.button(time, 0x110, wl_pointer::ButtonState::Released);
                pointer.frame();
                time = time.wrapping_add(10);
                i += 1;
            }
            "sleep" if i + 1 < args.len() => {
                let ms: u64 = args[i + 1].parse().expect("ms");
                let deadline = Instant::now() + Duration::from_millis(ms);
                while Instant::now() < deadline {
                    queue.flush().expect("flush");
                    queue.dispatch_pending(&mut Driver).expect("dispatch");
                    let left = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(left.min(Duration::from_millis(5)));
                }
                queue.roundtrip(&mut Driver).expect("roundtrip");
                i += 2;
            }
            other => panic!("unknown argument {other:?}"),
        }
    }
    queue.roundtrip(&mut Driver).expect("final roundtrip");
}
