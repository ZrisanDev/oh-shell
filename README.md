# oh-shell

A Quickshell-like desktop shell toolkit for Wayland, written in Rust, designed
for a tiny footprint (target: ≤15MB idle at feature parity, benchmarked per
feature — vs Quickshell's 150–300MB).

Frozen first-phase stack: `smithay-client-toolkit` (layer-shell, Wayland-only),
`calloop`, software rendering with `tiny-skia` + `cosmic-text` + FreeType
hinting, damage-tracked drawing. Declarative **TOML authoring** is the
authoring surface (modules/slots/tokens/expressions — no compiler, instant
reload planned). Push over poll; no animations by default; single process.

**Positioning**: Quickshell-visuals, waybar-config-simplicity, a footprint
nobody else measures per feature. niri-first.

**Status**: F2 complete — the bar renders from TOML (embedded default or
`OH_SHELL_CONFIG`): workspaces, focused app, clock **and tray** are
config-declared modules; oh-shell serves the SNI watcher when unowned and
renders SVG tray icons; notifications daemon v1 ships opt-in
(`[notifications] enabled`); idle footprint **16.1MB / 0.00% CPU** (see
`docs/f2-benchmark.md`; F1 in `docs/f1-benchmark.md`, F0 in
`docs/spike/`). Next: F3 live-reload + tray menus, F4 theme gallery,
F5 deep niri. See `odd/tasks/f2-tray-notifications.md`.
