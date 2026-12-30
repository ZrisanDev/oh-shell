# F17 T19 (S24) — idle CPU and memory optimization, measured

Evidence for T19 on branch `f17/sway-stable`. Method: measure first, change
only what a number convicts, drop what does not pay. No screenshots, no
windows on the live session, no config touched; the live release (user
session) was observed read-only and never restarted.

## Live observation (read-only) that framed the work

- With two MPRIS players `Playing` (brave + plasma-browser-integration) and
  every drawer closed, `busctl monitor` of both players showed ~28
  `PropertiesChanged`/30 s (≈1 Hz per player) — the browser cadence.
- Every one of those events reached `Shell::handle_media_event`, which ended
  in an unconditional `dirty_all()` + draw: a **full repaint of every strip
  surface** for a change that moves no visible pixel (the rail shows no
  media module and the position tick changes no text).
- Idle wakeups decomposed exactly: 5.3 ctx-switches/s = the 500 ms OSD
  backstop (2/s) + two permanent 300 ms debounce pollers (settings-save and
  config-reload, 3.3/s each — one only when a config file is watched).
- The heavy episodic windows (21–22 % in 10–30 s samples) correlate with
  user pointer activity and player bursts, not with a steady poller; the
  steady-state storm is the media-event repaint chain above.
- The plasma-browser-integration host churns DBus connections (~10/30 s);
  the tray thread's broad signal rule wakes on them, but that thread shows
  zero utime — not a target.
- `pactl subscribe` emitted nothing in a 6 s window while both players
  played (sink-input churn is filtered), so audio is not part of the storm.

## Headless harness (reproducible)

`docs/spike/t19/run_e2e.sh <binary> <idle|media|drawer> <seconds>` — private
`dbus-run-session` bus + `kwin_wayland --virtual` + private HOME/config (the
F13 recipe). `media`/`drawer` drive `tests/mpris_load.rs`
(`serve_two_brave_like_players`, an `#[ignore]`d load generator serving real
`GetAll`-answerable players that emit the browser cadence; the second player
at half rate). `drawer` also self-drives the Dashboard drawer through the
real rail-press path (`OH_SHELL_TEST_DRAWER`, new: open→close×2, ends
closed). Counters: 1 Hz `/proc` samples (RSS, PSS, threads, utime ticks, ctx
switches), `pmap -x` at end, and `WAYLAND_DEBUG=1` `damage_buffer` counting
for redraws. Serial suite: `cargo test -- --test-threads=1`.

## Results (release binaries, steady-state, same machine, same config)

| Scenario | Metric | Before | After | Δ |
| --- | --- | --- | --- | --- |
| idle 30 s | CPU (main proc) | 0.0–0.3 % | 0.0–0.3 % | — (already quiet) |
| idle | wakeups (ctx/s) | 5.3 | 2.0–2.1 | **−60 %** (both 300 ms pollers park) |
| two players playing, drawers closed | CPU | **11.6 %** | **0.39–0.53 %** | **−96 %** |
| same | wakeups | 8.9/s | 3.6/s | −60 % |
| same | full-strip repaints (`damage_buffer`) | 306 in 25 s (~12/s) | 50 in run, **0 after startup** | storm eliminated |
| after drawer use | post-close PSS | 22.0 MB | 23.2 MB | ≈1 MB (see below) |
| after drawer use | post-close RSS | 31.1 MB | 30.8 MB | ≈flat |
| after drawer use | peak RSS | 37.8 MB | 35.8 MB | −2 MB |
| binary size | | 12.2 MB | 12.2 MB | — |

Idle PSS sits at 14.7–14.9 MB vs 13.6–14.1 MB before: the small increase is
binary text (new gate/instrumentation code) inside ±0.7 MB run noise. RSS
idle is flat (21.3 vs 21.4 MB). Live L38 idle PSS (29 MB) included real
tray icons, avatar, weather and pulse state that the headless run does not
have; the harness measures the shell's own floors, and both floors move
together with the code.

### What produced the wins

1. **Media redraw gate** (`handle_media_event`): when no surface is showing
   media (audio panel, any open dashboard drawer — every tab draws media
   content — or the controls drawer), an event that leaves the media-island
   summary unchanged — the browser's 1 Hz progress tick — repaints
   nothing. Open surfaces keep the old contract (the seek groove, the card
   and the overview's progress ring track position; the 500 ms
   `dash_seek_tick` already repaints under an open dashboard, so events
   only sharpen what it paints). Pinned by three new tests (`closed_media_*`,
   `media_island_summary_*`); end-to-end by the damage counter (12/s → 0/s).
2. **Audio snapshot gate** (`handle_audio_event::State`): an identical
   snapshot (a pulse that moved nothing) no longer repaints the desktop.
3. **Parked debounce timers**: settings-save and config-reload timers no
   longer poll every 300 ms forever; each arms at the quiet window on the
   first real change and re-arms at the remainder while a burst continues
   (latency unchanged, idle wakeups gone).
4. **Clock gate**: the 10 s tick redraws only when the time/date string
   actually moved (5 of 6 ticks skipped).
5. **Bongo pace targeting**: the 10 fps bongo tick marked every bar and
   every output dirty; it now marks only the frames drawing the bongo, and
   only the strip that draws it (the visualizer tick's rule).
6. **Drawer-settle trim**: a drive that settles a closing drawer runs the
   launcher-close rule's `malloc_trim` once (cheap no-op otherwise).
7. **Settings-sheet pool released on close** (desktop sheet; the launcher
   close's rule) — idle PSS stops carrying the sheet's shm pages.

### Measured and rejected (kept out of the tree, with numbers)

- **`mallopt(M_ARENA_MAX, 2)`**: A/B×2 interleaved (idle and post-drawer)
  showed no measurable effect (idle PSS 14.6 vs 14.7 MB; post-close 23.5 vs
  23.4 MB; peak RSS equal within noise). Dropped.
- **All-dependencies `opt-level="s"`** (E1): binary 12.23→9.44 MB but only
  ~0.6 MB less resident text at idle — not enough to pay for a global perf
  risk on the render crates. Rejected.
- **oh-shell `opt-level=3`** (E2): interleaved A/B×3 showed NO drawer-anim
  CPU gain (median 86.9 %·s for both); only +1.1 MB binary and ~+2 MB
  post-close PSS. Rejected; the existing crate split stands.
- **Clearing the glyph raster cache (swash image cache) on drawer settle**:
  regressed the open→close→reopen pattern (each reopen re-rasterized every
  page glyph while the freed bitmaps fragmented the heap; plateau +1 MB).
  Reverted.
- **Freeing bongo frames after close**: the embedded asset decodes to
  200×126 × 2 frames ≈ 200 kB — re-decode churn per open for nothing.
  Rejected.
- **CJK font residency (+2.2 MB after dashboard use)**: the F15 curation
  already keeps only the seal family; the touch is the dashboard's 音 seal
  rendering, by design. Remaining cost, not waste.

### Remaining costs (honest floor)

- Idle wakeups 2.0–2.1/s: the 500 ms OSD expiry backstop (pacing it needs
  show-path timer re-arming plumbing across several call sites — left) plus
  the 10 s clock tick.
- The dashboard dwell redraws the whole top strip per bongo frame (10 fps
  by design, one strip per output after fix 5); partial-damage rendering
  inside a strip is the next structural step, not taken here.
- Post-use heap caches (~+4.9 MB: shaping/raster caches and page models)
  are live caches, not leaks; they plateau with content variety.
- 21 idle threads (7 main + audio/media/tray/artwork/wallpaper workers +
  zbus/blocking/async-io) — resident stacks are small; merging backends is
  a design change, not an optimization.
- `niri msg event-stream`, `pactl subscribe` and `swaybg` remain child
  processes; their RSS is not part of the shell's own RSS/PSS, and
  in-processing them is feature work (IPC protocol/wallpaper rendering),
  out of T19 scope.

## Validation

- `cargo test -- --test-threads=1`: 1333 passed, 0 failed (1182 unit incl.
  the three new gate tests + 55 + 52 + 42 + 1 + 1), 12 ignored harnesses.
  One run of the full suite hit the known L34-class intermittent
  (`the_worker_runs_a_queued_pick_before_the_pending_thumbs`, wallpaper
  worker ordering under load; wallpaper.rs untouched by T19) — green on
  rerun ×4 in isolation and on a full clean rerun.
- `cargo build --release`: clean.
- Harness runs above; raw CSVs/pmaps/logs under `docs/spike/t19/res-*`.
