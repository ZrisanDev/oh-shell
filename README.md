# oh-shell

A Quickshell-like desktop shell toolkit for Wayland, written in Rust, designed
for a tiny footprint (target: 20–60MB idle RSS vs Quickshell's 150–300MB).

Frozen first-phase stack: `smithay-client-toolkit` (layer-shell, Wayland-only),
`calloop`, software rendering with `tiny-skia` + `cosmic-text`, damage-tracked
drawing. Declarative TOML authoring is the planned authoring surface
(modules/slots/tokens/expressions). Push over poll; no animations by default;
single process.

**Status**: F0 spike — proving the render stack on niri (layer-shell surface +
damage tracking + RAM/CPU benchmark). See `odd/tasks/f0-spike.md` and
`docs/spike/`.
