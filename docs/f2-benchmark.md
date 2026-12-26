# F2 Benchmark — tray + notifications footprint

Measured on F2 (commits dc9241c..1bae575): the full bar — config-driven
islands (workspaces, focused app, Spanish clock), live SNI tray (oh-shell
serves the watcher AND hosts it; one registered item rendering an SVG icon),
notifications daemon compiled in but gated off (default) — idle after draw.
Same methodology as F0/F1: `scripts/benchmark.sh <pid> 8`, /proc sampling,
niri 26.04, DP-2.

## Results

| Process | Build | RSS | Peak | CPU idle |
| --- | --- | --- | --- | --- |
| **oh-shell F2** (bar + tray + notifications off) | release | **16.1 MB** | 16.1 MB | 0.00% |
| oh-shell F1 (bar, config-driven, no tray) | release | 13.0 MB | — | 0.12% |
| crabshell 1.4 (same scope: bar + tray + notifications) | release | 25.3 MB | — | 0.00% |
| quickshell (user config, reference) | — | 231 MB | — | — |

## Identity target (S5)

Target: ≤17 MB total idle with tray live and notifications compiled in.
**Met: 16.1 MB** (0.9 MB headroom). Still 1.5× under crabshell's release
number at comparable scope, 14× under Quickshell.

## What F2 cost

- F1 → F2 delta: +3.1 MB for the whole stack: zbus session (blocking,
  async-io — no tokio, verified absent from the graph), watcher+host roles,
  XDG icon resolver with PNG + SVG (resvg 0.49, default-features off,
  sharing our tiny-skia 0.12), tray island render + hit rects, notifications
  machinery (idle, gated off).
- Enabling `[notifications]` will add a DBus connection + banner surface on
  top of 16.1 — unmeasured until the user turns it on (measured then).

## Tray live verification (this session)

- busctl: oh-shell owns org.kde.StatusNotifierWatcher (pid), the
  arch-update item (pid 1891) is registered in RegisteredItems
- grim capture: the cachy-update SVG icon renders in the tray island right
  of the clock island
- Click → Activate path implemented off the event loop (user-verified pending)

## Reproduce

`cargo build --release`, `OH_SHELL_OUTPUT=DP-2 ./target/release/oh-shell &`,
`scripts/benchmark.sh "$(pgrep -x oh-shell)" 8`.
