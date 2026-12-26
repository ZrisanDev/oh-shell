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
| One bar (HDMI disabled in config) | F6 final | 15,944 kB | 27,484 kB* | 0.00% |
| Two bars (HDMI re-enabled live) | F6 final | 16,420 kB | 27,484 kB* | 0.00% |
| Reference: F5 two bars (docs/f5-benchmark.md) | F5 release | 15,888 kB | 15,888 kB | 0.00% |
| Reference: F5 one bar | F5 release | 15,240 kB | 15,240 kB | 0.00% |

\* Peak includes the settings-panel canvas at its new dynamic height
(576-611px): the shm pool grew to panel-max during panel use and stays
mapped for the process lifetime. Idle RSS after panel close settles
back to the numbers above.

## Reading

- **Cost of F6 over F5: ~0.5-0.7 MB total** (one bar +704 kB, two bars
  +532 kB): the second consumed event type (WindowLayoutsChanged feeds
  the windows map), the per-output rule/state, the reveal machinery and
  the taller settings-panel canvas. The strip itself is a 4px canvas
  that costs nothing while idle. CPU stays 0.00%.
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
