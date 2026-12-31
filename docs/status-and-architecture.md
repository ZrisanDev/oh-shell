# Project status and architecture notes

Moved verbatim from the original `README.md` introduction. The friendly
overview lives in the README; this file keeps the frozen-stack notes,
the compositor-IPC positioning and the per-phase status chronicle for
contributors. Benchmark evidence: `docs/f*-benchmark.md` and `docs/spike/`.

## Architecture and positioning

A Quickshell-like desktop shell toolkit for Wayland, written in Rust, designed
for a tiny footprint (target: ≤15MB idle at feature parity, benchmarked per
feature — vs Quickshell's 150–300MB).

Frozen first-phase stack: `smithay-client-toolkit` (layer-shell, Wayland-only),
`calloop`, software rendering with `tiny-skia` + `cosmic-text` + FreeType
hinting, damage-tracked drawing. Declarative **TOML authoring** is the
authoring surface (modules/slots/tokens/expressions — no compiler, instant
reload planned). Push over poll; no animations by default; single process.

**Positioning**: Quickshell-visuals, waybar-config-simplicity, a footprint
nobody else measures per feature. niri and sway (F17: the backend is
selected by the environment — `SWAYSOCK` set means sway's i3 IPC, else
`NIRI_SOCKET` means niri; with neither the bar still runs, one log line,
no workspace data). F17 T20: under niri everything compositor-bound —
event stream, the startup snapshot, the logout action — rides the
socket directly as JSON lines: no `niri msg` child process at all,
and no `niri` binary is required under sway either.

**Status**: F6 complete — **auto-hide**: a bar collapses to a 4px reveal
strip while the focused window spans the full width of its monitor and
comes back on hover (opt-in: `[behavior] auto_hide = true`); every
output can enable/disable its own bar from the settings panel's
"Monitores" section (live, no restart). Plus everything from F5:
**one bar per connected output** with hotplug, per-output focused-app
islands, and the compositor event stream consumed as **typed events**
(one startup snapshot, zero subprocess re-querying — niri's JSON lines
straight off `$NIRI_SOCKET` with no `niri msg` child at all, F17 T20,
or sway's binary i3 protocol mapped onto the same types: sway `visible`
is the per-output active flag, the tree's focus-stack head supplies each
workspace's active window, XWayland `window_properties.class` is the
app-id fallback, and the full-width auto-hide rule reads tiled node
rects — floating windows never hide the bar). A missing or unreachable
compositor IPC degrades to one log line; the shell keeps running. F4
still stands: TOML
rendering with **live reload**, tray with SVG icons and DBusMenu
menus, opt-in notifications v1, and the settings panel from the clock
popout. Idle footprint **15.9MB one bar / 16.4MB two bars / 0.00%
CPU** (see `docs/f6-benchmark.md`; F11 media in `docs/f11-benchmark.md`,
F5 in `docs/f5-benchmark.md`, F4 in `docs/f4-benchmark.md`, earlier in
`docs/` and `docs/spike/`).


Separate from the bar, the **F12 app launcher** (`oh-launcher`) ships as a
second binary: an on-demand search overlay that exists only while it is
open — idle footprint **14.5MB RSS / 7.3MB PSS, 0.00% CPU**, closed by
Escape, a launch, focus loss or the compositor (see `docs/f12-benchmark.md`
and the App launcher section below).
