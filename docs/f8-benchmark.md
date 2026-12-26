# F8 Benchmark — memory optimization

Measured 2026-12-26 on f8/memory: F7 stack plus the F8 fixes — the
popout close now releases the shm pool + trims the heap exactly like
the settings-panel close (shared helper), and the icon resolver cache
shrank to 64 entries. Same methodology: `scripts/benchmark.sh <pid> 8`,
/proc sampling, release build (fat LTO), one bar on DP-2 (user config).

## Results

| Scenario | Build | RSS | Pool (memfd) |
| --- | --- | --- | --- |
| Idle, fresh start | F8 final | 15,020 kB | 1,248 kB |
| Idle, F7 reference (docs/f7-benchmark.md) | F7 final | 15,252 kB | 1,248 kB |
| After popout open/close x2 (same process) | F8 final | 15,324 kB | **511 kB** |
| After popout/panel use, F7 reference | F7 final | 22,496 kB | 4,922 kB |
| Panel open (canvas touched, expected) | F8 final | 23,588 kB | 4,515 kB |

The F7 growth-to-22.5 MB is gone: tall surfaces (panel 592 px, popout
336 px since the calendar) still cost their canvas while open, but the
close paths now return the pool to bar size (511 kB observed, below
even the 1,248 kB startup pool because SCT re-allocates tighter) and
trim the heap. Steady state under real use: ~15.3 MB.

The panel-open number is the cost of rendering the 592 px surface —
inherent, released on close.

## Suite

`cargo test` 215/215 (F7 closed at 213): pool-byte formula unit, plus
the OH_SHELL_TEST_POPOUT hook (open/close x2, ends closed) as the live
RED/GREEN harness for the popout close path.
