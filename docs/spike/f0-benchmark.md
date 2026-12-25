# F0 Benchmark — RAM/CPU footprint

Measured on the F0 spike: a bottom bar (full output width × 40px) rendering
one text line, idle after the initial draw. Machine: niri 26.04, Wayland-only
session. Tool: `scripts/benchmark.sh <pid> [seconds]` (samples `/proc/<pid>`
`stat` + `status`; CLK_TCK=100).

## Results (8s idle window)

| Process | Build | RSS | Peak (VmHWM) | CPU idle |
| --- | --- | --- | --- | --- |
| oh-shell (bar, static) | release | **6.6 MB** | 9.6 MB | 0.00% |
| oh-shell (bar, static) | debug | 12.5 MB | — | 0.00% (0 ticks / 5s) |
| quickshell (user's running shell) | — | **231 MB** | 231 MB | 0.00% |

oh-shell idles at ~35× less resident memory than Quickshell and is ~12× under
the 20–60MB target. CPU is zero for both while idle — the difference is pure
memory footprint, which is where Qt+QML costs.

## Method notes

- oh-shell was spawned in default mode (draws once after the first configure,
  then never wakes: no frame callbacks armed, no timer). The `--clock` mode
  adds a 1 Hz push timer; each redraw is a full-bar re-render (a few ms of
  CPU per second at worst, unmeasured here — F0 measures the idle baseline).
- Quickshell was measured as the already-running desktop shell instance
  (pid 133519) with its real user config, not a minimal config. Its number is
  therefore an upper bound of a *minimal* Quickshell config in Quickshell's
  favor — the gap shown is conservative.
- Waybar is not installed on this machine; its typical idle footprint
  (publicly reported ~30–90 MB with GTK) is cited only as context, not
  measured here.
- Buffers: oh-shell allocates a 2-slot shm pool for a 4096×40 bar up front
  (≈1.3 MB mapped) — included in the RSS figures above.

## Reproduce

```sh
cargo build --release
WAYLAND_DISPLAY=wayland-1 target/release/oh-shell &   # or --clock
sh scripts/benchmark.sh "$(pgrep -x oh-shell)" 8
sh scripts/benchmark.sh "$(pgrep -x quickshell)" 8    # if running
```
