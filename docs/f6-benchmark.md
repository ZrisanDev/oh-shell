# F6 Benchmark — auto-hide bar

Measured on F6 (commits a5288e9..HEAD on f5/deep-niri): the full F5
stack plus the auto-hide machinery — typed `WindowLayoutsChanged` and
`WorkspaceActiveWindowChanged` consumption, the per-output hide rule,
the 4px reveal strip mode and the `[behavior] auto_hide` switch. Same
methodology as F0–F5: `scripts/benchmark.sh <pid> 8`, /proc sampling,
niri 26.04-modified, release build, two bars (DP-2 + HDMI-A-2), user
config with `[behavior] auto_hide = true`.

## Results

| Run | Build | RSS | Peak | CPU idle |
| --- | --- | --- | --- | --- |
| Two bars, F6 idle | F6 release | 15,920 kB | 15,920 kB | 0.00% |
| Reference: F5 two bars (docs/f5-benchmark.md) | F5 release | 15,888 kB | 15,888 kB | 0.00% |

## Reading

- **No regression**: +32 kB over F5 — the second event type and the rule
  recompute ride the existing push path; the strip is a 4px canvas that
  costs nothing while idle.
- Live behavior verified on DP-2 (1728×1080): focusing the maximized
  column collapses the bar (window shadow renders from y=0, exclusive
  zone released, window tile grows to full height); de-maximizing
  restores the 39px bar and the window reflow matches (tile height
  shrinks by the reserved strip). Hover reveal is the user's
  interactive check.
- Fullscreen coverage was verified as niri behavior, not implemented:
  a fullscreen window renders above the Top layer per the niri
  documentation ("Layer-Shell Components"), hiding the bar with no
  oh-shell code involved.
