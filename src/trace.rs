//! Opt-in stderr tracing (F17 T11 S14): `OH_SHELL_TRACE_HOVER=1` prints one
//! line per hover decision, popout state change and popout draw, so a live
//! failure can be captured without rebuilding. Off by default: the flag is
//! parsed once and every call site rides [`hover_line`]'s guard, so the
//! disabled path costs one relaxed static read and no formatting.

use std::env;
use std::sync::OnceLock;

static HOVER: OnceLock<bool> = OnceLock::new();

fn enabled() -> bool {
    *HOVER.get_or_init(|| {
        matches!(
            env::var("OH_SHELL_TRACE_HOVER").as_deref(),
            Ok("1") | Ok("on") | Ok("true") | Ok("TRUE")
        )
    })
}

/// Prints one hover-trace line. The closure keeps the formatting cost off
/// the disabled path: `trace::hover_line(|| format!("[hover] ..."))`.
pub fn hover_line(line: impl FnOnce() -> String) {
    if enabled() {
        eprintln!("{}", line());
    }
}
