# F7 Benchmark — chips deepening

Measured on F7 (commits c22b068..702fe27 on f7/chips-deepening): the
full F6 stack plus urgency dots on workspace chips, click-to-switch
(`niri msg action` spawns only on click), the focused-app XDG icon
resolver (cached lookups) and the month calendar in the clock popout.
Same methodology as F0–F6: `scripts/benchmark.sh <pid> 8`, /proc
sampling, niri 26.04-modified, release build (fat LTO), user config
(`[output.HDMI-A-2] enabled = false`, so one bar on DP-2 — the daily
state the user left the shell in).

## Results

| Run | Build | RSS | Peak | CPU idle |
| --- | --- | --- | --- | --- |
| One bar (DP-2, user config) | F7 final | 15,252 kB | 15,252 kB | 0.00% |
| Reference: F6 one bar (docs/f6-benchmark.md) | F6 final | 15,944 kB | 27,484 kB | 0.00% |
| Reference: F5 one bar (docs/f5-benchmark.md) | F5 release | 15,240 kB | 15,240 kB | 0.00% |

Idle is flat versus F5 and below F6: the urgency path adds no steady
work (event-driven patch + one dot per chip), the icon resolver only
runs on focus changes (HashMap hits afterwards) and the calendar exists
only inside the popout surface, which allocates on open.

The popout canvas grew from 166 px to 336 px (the calendar block);
the extra shm buffer is paid on the first clock click, not at idle.
`BAR_HEIGHT_POPUP` is the only geometry change; the bar strip itself is
untouched.

## Suite

`cargo test` 210/210 (F6 closed at 200): urgency mapping/patch + pixel
dot, click hit-test + switch args, config parse/default for
`workspace_click_switch`, settings toggle round-trip, icon slot layout
delta + white-pixel probe, label swap/truncate, calendar grid shapes,
popup calendar wiring.
