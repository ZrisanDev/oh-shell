# F4 Benchmark — settings panel + theme gallery footprint

Measured on F4 (commits 41c6e30..11e8d3d): the full bar — the F3 stack
(config-driven islands, live SNI tray, notifications gated off, config
live-reload armed on the OH_SHELL_CONFIG file) plus the F4 additions:
settings round-trip machinery, theme gallery data and the panel surface
code (compiled in, idle — the panel surface exists only while open).
Same methodology as F0–F3: `scripts/benchmark.sh <pid> 8`, /proc
sampling, niri 26.04, DP-2, release build. Bar running from
`~/.config/oh-shell/config.toml`.

## Results

| Process | Build | RSS | Peak | CPU idle |
| --- | --- | --- | --- | --- |
| **oh-shell F4** (bar + tray + panel code idle) | release | **16.5 MB** | 16.5 MB | 0.00% |
| oh-shell F3 (bar + tray + watcher + menu client) | release | 16.0 MB | 16.0 MB | 0.00% |
| oh-shell F2 (bar + tray) | release | 16.1 MB | 16.1 MB | 0.00% |
| crabshell 1.4 (same scope, plus settings GUI) | release | 25.3 MB | — | 0.00% |
| quickshell (user config, reference) | — | 231 MB | — | — |

## Identity target (S7)

Target: ≤17 MB total idle. **Met: 16.5 MB** (0.5 MB headroom). The
panel adds only code size while closed — the surface exists while open
(transient; not measured). Still 1.5× under crabshell at comparable or
larger scope (crabshell ships no settings GUI at all), 14× under
Quickshell.

## What F4 cost

- F3 → F4 delta: +0.5 MB for the settings model, the toml_edit
  round-trip machinery, the theme gallery data and the panel rendering
  code. No new daemons, threads or connections while closed.

## Live verification (S7) — the loop that sells it

Panel → change → write → F3 watcher → instant redraw. To be verified
by the user: gear in the popout opens the panel; toggle/slider/theme
changes apply live; their config comments survive.

## Reproduce

`cargo build --release`,
`OH_SHELL_CONFIG=$HOME/.config/oh-shell/config.toml OH_SHELL_OUTPUT=DP-2
./target/release/oh-shell &`,
`scripts/benchmark.sh "$(pgrep -x oh-shell)" 8`.
