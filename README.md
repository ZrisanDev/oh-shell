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

**Status**: F4 complete — the bar renders from TOML (embedded default or
`OH_SHELL_CONFIG`) and **reloads live**: edit the file, the bar redraws
instantly; a broken TOML keeps the running bar. Workspaces, focused app,
clock **and tray** are config-declared modules; oh-shell serves the SNI
watcher when unowned, renders SVG tray icons and opens **DBusMenu
context menus on right-click**; notifications daemon v1 ships opt-in
(`[notifications] enabled`, now a native config table); and a
**settings panel** opens from the gear in the clock popout: theme
gallery, appearance sliders and behavior toggles, all applied live
through the reload. Idle footprint **16.5MB / 0.00% CPU** (see
`docs/f4-benchmark.md`; F3 in `docs/f3-benchmark.md`, F2 in
`docs/f2-benchmark.md`, F1 in `docs/f1-benchmark.md`, F0 in
`docs/spike/`). Next: F5 deep niri. See `odd/tasks/f4-settings-panel.md`.

## Configuration

oh-shell reads a TOML document: the embedded Tokyo Night default, or
`OH_SHELL_CONFIG` (typically `~/.config/oh-shell/config.toml`). The file
**live-reloads**: save it and the bar redraws instantly — a broken file
keeps the running bar and logs the parse error, no restart ever.
Don't want to hand-edit? Click the clock to open the popout, then the
**gear button**: a settings panel (themes, sliders, toggles) that edits
this same file in place — your comments survive.

```toml
[tokens]                # theme values every module can reference
bg = "#1a1b26"
accent = "#7aa2f7"

[module.tray]
type = "tray"
icon_size = 18          # px per item icon
menu = true             # right-click opens the item's DBusMenu popup
                        # set false if you never use it (default: true)

[[slot]]                # one island per slot, laid out left to right
modules = ["workspaces"]
```

Modules: `workspaces`, `focused_app`, `clock`, `tray`. Notifications are
opt-in — `[notifications] enabled = true` — and skipped politely if
another daemon already owns the bus name.
