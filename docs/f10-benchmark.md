# F10 Benchmark — audio control center

Evidence for the F10 working tree (T1 and T2 landed: afe23b0, fc522b9,
23f4f80; this T3 evidence round uncommitted): the audio backend
(`src/audio.rs`), the two live indicators and the shared on-demand panel
(`src/render.rs`, `src/main.rs`). Unlike F0–F9 this round runs WITHOUT a
compositor and WITHOUT touching real audio: the numbers below are test-suite
measurements, cost models pinned by existing tests, and formula-derived
bounds — process-level RSS sampling needs a live bar and is explicitly not
claimed here.

## Results

| Evidence | Source | Result |
| --- | --- | --- |
| Full suite | `cargo test`, 3 consecutive runs | 288 passed; 0 failed; 1.19 s / 0.99 s / 0.99 s |
| Audio backend, isolated | `cargo test audio::tests` | 32 passed; 0.47 s |
| All audio-linked tests (backend + shell + render + pipeline) | `cargo test audio` | 54 passed; 0.58 s |
| Integrated pipeline chain (new in T3) | `cargo test audio_pipeline` | 8 passed; 0.31 s |
| Compiler | `cargo check` | 0 errors, 27 warnings (= pre-T3 baseline) |

## Query cost per event burst (pinned by existing tests)

The backend's cost model: one `pactl subscribe` child is the only event
source; a burst of pulses coalesces under one absolute 150 ms window into
ONE refresh, and one refresh costs exactly 4 bounded child queries (2
`wpctl get-volume` + 2 `pactl get-default-name`).

- `pulses_coalesce_and_dedupe_snapshots`: a 7-line burst (4 relevant sink/
  source/server events) yields exactly 1 coalesced refresh — 2 sink queries
  total including the initial read — and an identical snapshot is not
  re-emitted (0 further events).
- `client_noise_does_not_trigger_refreshes`: 200 ms of 25 ms-interval
  client churn (exactly what our own refresh queries create) costs 0
  refreshes: 1 sink query, the startup read. The C-locale filter keeps the
  recursion measured in L9 (8 sink queries in 200 ms) at zero.
- `continuous_events_refresh_on_absolute_deadline`: events every 5 ms —
  faster than the window, forever — still refresh at most once per window
  (observed 4–14 refreshes over ~8 test windows; production window 150 ms,
  so ≤ ~6.7 refreshes/s under saturation), never starving.

## No polling (timer assertions)

The loop blocks on one `recv`; there are no idle timers. Observable in the
tests: `client_noise` asserts exactly 1 query across 200 ms of churn (an
idle or polling backend would query more); `stream_loss_then_on_demand_revival`
shows a lost stream costs nothing until an explicit `Refresh` or
command revives it (panel open = the single on-demand load, asserted at the
shell level by the T3 integration tests: one `Refresh` per open and
zero commands with no events); `refresh_command_forces_reemission` and
`failed_writes_are_surfaced_and_resync_state` cover the only other
emission triggers (forced refresh, forced resync after a failed write).

## Process bounds

Every query and action child is spawned under coreutils `timeout
--kill-after` with per-pipe output capped at 64 KiB:

- Byte cap: `process_executor_bounds_captured_output` (64 KiB per pipe).
- Deadline: 5 s wall clock + 1 s kill grace in production;
  `process_executor_recovers_from_silent_sleeper` and
  `..._when_pipes_close_early` recover in ~0.4 s against injected
  300 ms/100 ms deadlines, verified orphan-free.
- Readiness: startup-only window of 5.5 s (probe every 50 ms); expiry
  surfaces a best-effort state plus an explicit `StreamLost` —
  `delayed_registration_change_is_in_initial_snapshot` and
  `readiness_expiry_surfaces_and_revival_stays_healthy`. The deadline
  proves termination, not readiness (L12 limitation, unchanged).
- The long-lived `pactl subscribe` is deliberately unwrapped; its health
  shows only as pulses or `StreamLost`.

## Surface bound (formula, not a measurement)

While the panel is open, the host bar's canvas grows to
`audio_panel_surface_height(bar_height) = bar_height + 186` px
(`s1_...` pins the geometry). Canvas bytes are
`width × (bar_height + 186) × scale² × 4` while open — e.g. 1680 px at
scale 1 with a 40 px strip: ~1.19 MiB above the ~262 kB strip — released
on close by the pool shrink (`schedule_pool_shrink_and_trim`, pinned by
`bar_canvas_pool_bytes`). This is the same pool accounting as F8; it is a
bound, not an allocation measurement.

## Live verification

Pending, by design of this round: no compositor ran, so there is no RSS/CPU
sampling, no `scripts/benchmark.sh` pass, and no human click-through of the
panel. Everything above is what is verifiable without one; the F9 protocol
(/proc sampling on DP-2, `dbus-run-session` with a copy of the daily
config) applies unchanged when a live pass is wanted.

## Limits

- One machine, debug test binaries for timings; the numbers are suite
  wall times, not release-build process behavior.
- Query-cost figures are per-test pinned models (injected `Executor`/
  `EventStream` fakes, 20 ms test coalesce window vs 150 ms production);
  real PipeWire timing is not sampled.
- No memory claim beyond the canvas formula above; RSS attribution
  requires the pending live pass.
- R3-3 (a WriteFailed line can be cleared before presentation when its
  resync lands on a pending frame) and R3-4 (disabling the audio module
  leaves the panel open) are pinned as current behavior by the T3
  integration tests — documented, not fixed; both remain recorded
  follow-ups.
