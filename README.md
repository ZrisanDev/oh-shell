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

**Status**: F1 complete — the bar renders from TOML (embedded default or
`OH_SHELL_CONFIG`): workspaces, focused app and clock are config-declared
modules; idle footprint **13.0MB / 0.12% CPU** (see
`docs/f1-benchmark.md`; F0 baseline in `docs/spike/`). Next: F2 tray
(SNI over DBus), F3 live-reload, F4 theme gallery, F5 deep niri.
See `odd/tasks/f1-toml-core.md`.
