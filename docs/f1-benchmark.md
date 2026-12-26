# F1 Benchmark — config-driven bar RAM/CPU footprint

Measured on F1 (commit dc9241c + workspace-sort fix): the full Tokyo Night
bar — workspaces (sorted, per-output), focused app, Spanish clock, config
layer (embedded default TOML parsed at startup) — idle after draw. Machine:
niri 26.04, Wayland-only, DP-2 1680x1050. Tool: `scripts/benchmark.sh <pid> 8`
(same methodology as F0: /proc sampling, 8s window, CLK_TCK=100).

## Results

| Process | Build | RSS | Peak (VmHWM) | CPU idle |
| --- | --- | --- | --- | --- |
| oh-shell F1 (bar, config-driven, live modules) | release | **13.0 MB** | 13.0 MB | 0.12% |
| oh-shell F0 (hardcoded bar + popout, spike) | release | 12.3 MB | — | 0.00% |
| crabshell 1.4 port (same scope + tray) | debug (supervised) | 24.4 MB | 24.4 MB | 0.38% |
| crabshell 1.4 port | release | 25.3 MB | 25.3 MB | 0.00% |
| quickshell (user config, reference) | — | 231 MB | — | 0.00% |

## Identity target

S6: ≤15 MB idle with live modules (workspaces + clock + focused app).
**Met: 13.0 MB** — 1.9× under crabshell's same-scope 24.4 MB, 17.8× under
Quickshell. Headroom to the target: 2.0 MB — F2's tray (est. +2–4 MB with a
DBus SNI watcher) will be measured against the same bar; if it lands over
15 MB the target is revisited with data, not relaxed silently.

## Notes

- CPU 0.12% vs F0's 0.00%: the config parse happens once at startup; idle
  wakeups are the 10s clock cadence + niri event pushes. Debug-vs-release
  does not move RSS (runtime allocations dominate — same finding as the
  crabshell trial).
- Workspaces are sorted by index client-side (niri reports creation order);
  fix shipped with F1 after a 3-workspace capture exposed the unsorted order.
- Reproduce: `cargo build --release`, `OH_SHELL_OUTPUT=DP-2
  ./target/release/oh-shell &`, then `scripts/benchmark.sh "$(pgrep -x
  oh-shell)" 8`.
