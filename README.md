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

**Status**: F5 complete — **one bar per connected output**: plug or unplug a
monitor and its bar appears/disappears live; each bar keeps its own
workspaces, its own focused-app island and its own popout. The niri
event stream is consumed as **typed events** (one startup snapshot,
zero subprocess re-querying — the process holds exactly one child, the
event stream itself). Everything from F4 still stands: TOML rendering
(embedded default or `OH_SHELL_CONFIG`) with **live reload**, tray with
SVG icons and DBusMenu right-click menus, opt-in notifications v1
(`[notifications] enabled`), and the settings panel from the gear in
the clock popout. Idle footprint **15.2MB one bar / 15.9MB two bars /
0.00% CPU** — the whole second bar costs ~0.65MB (see
`docs/f5-benchmark.md`; F4 in `docs/f4-benchmark.md`, F3 in
`docs/f3-benchmark.md`, F2 in `docs/f2-benchmark.md`, F1 in
`docs/f1-benchmark.md`, F0 in `docs/spike/`). Next: F6 — deep chips
(urgency, window counts), per-output TOML, overview. See
`odd/tasks/f5-deep-niri.md`.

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
