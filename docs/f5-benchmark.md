# F5 Benchmark — typed IPC + one bar per output

Measured on F5 (commits aeddd5d..2246046): the full F4 stack plus the F5
changes — the niri event stream is now parsed into typed events (one
startup snapshot, zero subprocess re-querying per event), and the bar
runs one surface per connected output (two bars on DP-2 + HDMI-A-2 in
the two-bar run). Same methodology as F0–F4: `scripts/benchmark.sh
<pid> 8`, /proc sampling, niri 26.04-modified, release build. Bar
running from `~/.config/oh-shell/config.toml`.

## Results

| Run | Build | RSS | Peak | CPU idle |
| --- | --- | --- | --- | --- |
| One bar (OH_SHELL_OUTPUT=HDMI-A-2) | F5 release | 15,240 kB | 15,240 kB | 0.00% |
| Two bars (all outputs) | F5 release | 15,888 kB | 15,888 kB | 0.00% |
| Reference: F4 build, single bar, running daily | F4 release | 15,900 kB | — | 0.00% |

## Reading

- **Two bars beat the S3 target by 3MB**: the spec allowed ≤19MB idle
  with both monitors; the whole second bar (surface, pool, per-output
  draw state) costs ~0.65MB over the single-bar run. Shared process,
  shared engine, pools sized to each bar's canvas only.
- **Single-monitor has no regression** — it improved: F4 measured
  15.6–16.5MB idle; F5 lands at 15.2MB. The typed IPC wiring deleted
  the old poke+requery path that spawned two `niri msg` subprocesses on
  every compositor event; the process now holds exactly one long-lived
  child (`niri msg --json event-stream`).
- **CPU stays at 0.00%** idle on both runs: push-driven redraws only,
  frame callbacks gate every surface independently.
- The F4 peak (25.7MB VmHWM on the daily bar) reflects settings-panel
  use history, not idle; F5 idle peaks equal their RSS (no panel
  opened during sampling).

Methodology unchanged from F0–F4; numbers are comparable across the
docs/f*-benchmark.md series.
