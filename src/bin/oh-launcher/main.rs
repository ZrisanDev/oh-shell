//! oh-launcher — on-demand F12 application launcher (S1–S2).
//!
//! A standalone Wayland overlay: opens centered, takes the keyboard, ranks
//! the installed applications, and hands the selected desktop entry to
//! `gio launch` (F12 T1/T2/T3 modules wired by the T4 window). Escape, a
//! successful launch, keyboard focus loss, or a compositor close ends the
//! process. The bar (`oh-shell`) is untouched; `default-run` in Cargo.toml
//! keeps bare `cargo run` on the bar.
//!
//! Module wiring mirrors `tests/launcher_view.rs` verbatim — `#[path]`
//! declarations so `crate::catalog`/`crate::view`/`crate::launch` resolve
//! identically in the binary and the test harness. `input.rs` and
//! `window.rs` live beside these files and carry the T4 behavior plus its
//! pinned tests.

#[path = "catalog.rs"]
mod catalog;
#[path = "input.rs"]
mod input;
#[path = "launch.rs"]
mod launch;
#[path = "view.rs"]
mod view;
mod window;

fn main() -> anyhow::Result<()> {
    window::run()
}
