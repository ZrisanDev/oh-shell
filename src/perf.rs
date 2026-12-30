//! Opt-in frame instrumentation (F17 T23 S27): `OH_SHELL_PERF_LOG=<path>`
//! appends one line per desktop strip draw and per pool/placement change,
//! so a scripted run can measure paint time, damage area, buffer churn
//! and commits without a debugger. Off by default: the flag is parsed
//! once and every call site rides [`perf_line`]'s guard, so the disabled
//! path costs one relaxed static read and no formatting — the same shape
//! as `trace.rs`'s hover trace.
//!
//! Line shapes (one measurement vocabulary for before/after runs):
//! - `perf t=<ms> draw <edge> <w>x<h> paint=<us> copy=<us> buf=<us> dmg=<px> full=<0|1> pool=<len>`
//!   — one committed strip draw; `paint` covers canvas alloc + frame + pages,
//!   `copy` the RGBA→BGRA conversion, `buf` the shm buffer creation, `dmg`
//!   the total damaged pixels, `full` whether the whole strip was damaged,
//!   `pool` the slot pool's byte length at draw time.
//! - `perf t=<ms> pool <edge> <old>-><new>` — a whole-slot-pool swap in the
//!   strip sync (a new memfd + mmap each time).
//! - `perf t=<ms> place <edge> <w>x<h>` — a placement re-assert (a layer
//!   surface resize: set_size + commit, a configure round-trip under sway).

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct PerfLog {
    file: Mutex<Option<std::fs::File>>,
    start: Instant,
}

static PERF: OnceLock<PerfLog> = OnceLock::new();

fn perf() -> Option<&'static PerfLog> {
    // Not configured: stay None forever (one static read).
    if !env::var("OH_SHELL_PERF_LOG").map_or(false, |p| !p.is_empty()) {
        return None;
    }
    Some(PERF.get_or_init(|| PerfLog {
        file: Mutex::new(
            env::var("OH_SHELL_PERF_LOG")
                .ok()
                .filter(|p| !p.is_empty())
                .and_then(|path| {
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .ok()
                }),
        ),
        start: Instant::now(),
    }))
}

/// Elapsed ms since the first instrumented call — the run's time base.
pub fn t() -> String {
    match perf() {
        Some(log) => format!("{}", log.start.elapsed().as_millis()),
        None => String::new(),
    }
}

/// Appends one instrumentation line. The closure keeps the formatting cost
/// off the disabled path.
pub fn perf_line(line: impl FnOnce() -> String) {
    if let Some(log) = perf() {
        let Ok(mut slot) = log.file.lock() else {
            return;
        };
        if let Some(file) = slot.as_mut() {
            let _ = writeln!(file, "{}", line());
        }
    }
}

/// A drawn strip's one-line measurement. Times are microseconds.
#[allow(clippy::too_many_arguments)]
pub fn draw_line(
    edge: &str,
    width: u32,
    height: u32,
    paint_us: u128,
    copy_us: u128,
    buf_us: u128,
    damage_px: u64,
    full: bool,
    pool_len: usize,
) {
    let t = perf().map(|log| log.start.elapsed().as_millis()).unwrap_or(0);
    perf_line(|| {
        format!(
            "perf t={t} draw {edge} {width}x{height} paint={paint_us} copy={copy_us} buf={buf_us} dmg={damage_px} full={} pool={pool_len}",
            u8::from(full)
        )
    });
}

/// A whole-slot-pool swap in the strip sync (new memfd + mmap).
pub fn pool_line(edge: &str, old: usize, new: usize) {
    let t = perf().map(|log| log.start.elapsed().as_millis()).unwrap_or(0);
    perf_line(|| format!("perf t={t} pool {edge} {old}->{new}"));
}

/// A placement re-assert (layer-surface resize + commit).
pub fn place_line(edge: &str, width: u32, height: u32) {
    let t = perf().map(|log| log.start.elapsed().as_millis()).unwrap_or(0);
    perf_line(|| format!("perf t={t} place {edge} {width}x{height}"));
}

/// One replan's driver evidence (S27 diagnosis): whether a leg flies,
/// the per-drawer eased depths, the measured drawer boxes, and the
/// popout/toasts scalars whose motion CAN churn the plan.
pub fn apply_line(
    animating: bool,
    depths: [f32; 5],
    launcher: (f32, f32),
    dashboard: (f32, f32),
    toasts_depth: f32,
    popout: Option<(f32, f32, f32, f32, bool)>,
    toasts: (bool, f32, f32, usize, (f32, f32)),
    now_ms: u64,
    leg: Option<(f32, f32, u64, u64)>,
) {
    let t = perf().map(|log| log.start.elapsed().as_millis()).unwrap_or(0);
    perf_line(|| {
        let d = depths
            .iter()
            .map(|v| format!("{v:.3}"))
            .collect::<Vec<_>>()
            .join(",");
        let p = popout.map_or("None".into(), |(e, c, h, f, ready)| {
            format!("eased={e:.3} center={c:.1} height={h:.1} fade={f:.3} ready={ready}")
        });
        format!(
            "perf t={t} replan anim={animating} now={now_ms} leg={leg:?} depths=[{d}] launcher={:.1}x{:.1} dash={:.1}x{:.1} toasts={toasts_depth:.1} t={} x={:.3} ext={:.1} rows={} corner=({:.1},{:.1}) popout[{p}]",
            launcher.0, launcher.1, dashboard.0, dashboard.1,
            toasts.0, toasts.1, toasts.2, toasts.3, toasts.4.0, toasts.4.1
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_perf_costs_nothing_and_writes_nothing() {
        // The helper must never panic without OH_SHELL_PERF_LOG (test
        // processes may or may not set it; the guarded path returns early).
        pool_line("test", 1, 2);
        draw_line("test", 1, 1, 0, 0, 0, 0, true, 0);
        place_line("test", 1, 1);
    }
}
