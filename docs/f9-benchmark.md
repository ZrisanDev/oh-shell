# F9 Benchmark — notification center

Measured on the F9 working tree (T1–T4 landed: 0bc6097, 915f17b,
5354bd1, plus the uncommitted banner-configure fix): the F8 stack plus
the notification center (history deque cap 50 + unseen count, DND gate
with critical bypass, the bell chip module and the center surface
section). Methodology as in F0–F8: `scripts/benchmark.sh <pid> 8`,
/proc sampling, release build (fat LTO), one bar on DP-2. The run used
`dbus-run-session` with a copy of the daily config and
`[notifications] enabled = true`: one temporary bar, mako and the daily
bar untouched.

## Results

| Run | Build | RSS | Peak | CPU |
| --- | --- | --- | --- | --- |
| First 8 s window (startup included, not idle) | F9 working tree | 15,212 kB | — | 0.12% |
| Second 8 s, after two notifications | F9 working tree | 15,512 kB | — | 0.00% |
| After opening and closing the center (/proc status) | F9 working tree | 15,884 kB | 21,544 kB* | — |
| Reference: F8 reading (docs/f8-benchmark.md) | F8 release | 15,020 kB | n/a | 0.00% |

\* VmHWM is the process lifetime high-water mark. It is a peak, not
steady memory, and it cannot be attributed to a particular allocation
or surface.

## Reading

Observed differences between samples of this run, with no causal
attribution:

- 15,212 → 15,512 kB after two notifications: **+300 kB**.
- 15,512 → 15,884 kB after the center closed: **+372 kB**.
- Against the F8 idle reading of 15,020 kB: **+192 kB**. F8 is a
  different run on different code with its own configuration, so it is
  a reference point, not a matched control.

The first window includes startup and is not an idle figure; CPU in the
second window was 0.00%. The post-close CPU was not measured. A single
run cannot separate the +372 kB residual from allocator retention.

## Live verification

- Corrected release build on DP-2. The first run crashed on remap after
  hide: the banner surface was drawn after an unmap, before its new
  configure was acked. Fixed by the `BannerConfigure` lifecycle in
  `src/main.rs` — a bufferless commit requests a configure, only the
  latest acked configure draws, and hide forgets the ack (4 unit tests).
- Human retest: with DND on, a normal and a critical notification
  showed only the critical banner; both were recorded in the center.
  Row click dismissed one entry and **Limpiar** cleared the rest.

## Suite

`cargo test` 224/224: daemon DND gate with critical bypass and the
always-sent `Received` event, history/unseen state, the bell module
layout and badge, center layout/hit-tests/actions, and the banner
configure lifecycle.

## Limits

- Not reviewed, not installed: this is a working-tree release build in
  an isolated session, not the shell the user runs daily.
- One run per scenario, one bar, 8 s windows; no averaging.
- v1 scope holds: history and DND are in-memory, and D-Bus notification
  actions remain out of scope.
