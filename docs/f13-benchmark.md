# F13 Benchmark — OSD indicators

Evidence for the F13 OSD at `ff463d1` (T1–T3 landed): the state machine
(`src/osd.rs`), the themed painter (`src/osd/view.rs`), the passive overlay
(`src/osd/window.rs`) and the event wiring (`src/main.rs`). Like F12, this
round runs the **release binary end-to-end on a real (virtual) compositor** —
KWin 6.8.4 (`kwin_wayland --virtual`) — inside a fully private session:
private `HOME`/`XDG_*`/`TMPDIR` root, a private `dbus-run-session` bus, and a
private `PATH` whose `wpctl`/`pactl`/`gammastep`/`pkill`/`niri` are fakes.
Audio changes are injected through the real backend: the fake `pactl
subscribe` is a long-lived child the shell itself spawns, and state moves are
driven by state-file edits plus a pulse FIFO. Protocol-level truth was
captured with `WAYLAND_DEBUG=1` piped through a per-line wall-clock
timestamper. Measured: silent startup, show latency, five real expiry windows,
remap after unmap, cross-device switch with window restart, duplicate silence,
simulated audio event stream loss staying silent, and idle↔show PSS.
**Not claimed**: pixels on screen (no screenshots — KWin's ScreenShot2 needs
portal authorization unavailable in the bare session), brightness end-to-end
(no pointer-injection protocol on the virtual compositor — probed, see
Limits), same-process revival after that stream loss (needs a pointer-driven
panel open; pinned by tests instead), and display removal (not exercised
live; see Limits).

Round scope: T4 is a verification-and-documentation task — **no production
code changed** in this round (working tree carries only this doc and a
README section), so the strict RED/GREEN/PRESERVE lifecycle does not apply
(docs exception); validation is the E2E run below plus the focused suites
and `git diff HEAD --check`.

## Harness sketch

The cargo commands are exact; the Wayland block below is a **sketch of the
harness shape**, not a turnkey script — it only runs against the fake
binaries and private environment specified under Isolation recipe (this
round drove them from a private sandbox root, not from the repo):

```bash
cargo build --release --bin oh-shell      # artifact at ff463d1: 11,113,692 bytes
cargo test --bin oh-shell osd             # 36 passed, 0 failed (state + wiring + lifecycle + geometry)
cargo test --test osd_view                # 37 passed, 0 failed (pixel harness)

# sketch of the isolated session (private env + fakes required, see "Isolation recipe")
kwin_wayland --virtual --socket wayland-f13   # inside dbus-run-session, private env
WAYLAND_DISPLAY=wayland-f13 ... target/release/oh-shell   # private env, WAYLAND_DEBUG=1 | ts
# edit the fake sink state file, write "sink:" to the pulse FIFO -> the pill paints on wl_surface@14
```

## Results

| Evidence | Source | Result |
| --- | --- | --- |
| Silent startup | OSD surface requests, first 29 s | surface `wl_surface@14` (`zwlr_layer_surface_v1@15`, Layer 3 = Overlay, namespace `oh-shell-osd`) created with passive geometry but **0 commits, 0 attaches, 0 configures** while the rest of the shell committed 38× — the bar maps, the OSD never does |
| Output pill show | pulse → paint, phase 1 | **0.177 s** (150 ms coalesce + `wpctl` query + dispatch): re-assert anchor/margin/exclusive/keyboard/input-region → `set_size(168, 44)` → **bufferless commit** → KWin `configure(2, 168, 44)` → `ack_configure` → `damage_buffer(168×44)` + `attach(wl_buffer)` + `commit` → `enter` |
| Expiry window | 5 show→hide pairs, wall clock | **1.914 / 1.981 / 1.859 / 1.897 / 1.984 s** — all inside `[1.5, 2.0)` (1.5 s deadline + ≤ 500 ms tick quantization); hide is exactly one `attach(null, 0, 0)` + commit |
| Hidden remap | show after unmap, phase 2 | the next show **re-asserts all passive geometry** and passes a fresh configure serial (3) before a new buffer attaches — an unmap forgets nothing that matters |
| Mic pill | phase 3: sink frozen at 0.45, mic 0.80→0.90 [MUTED] | show fired on a source-only pulse — the state machine can only trigger on the changed device, so the painted kind is necessarily Mic (kind→pixels pinned by `osd_view` 37/37) |
| Last change wins | phase 4: mic→output 0.610 s apart | two buffer attaches, **zero null-attaches between** (no flicker), and the hide landed **1.897 s after the second show** — the single window restarted on the later change |
| Duplicates don't extend | phase 5: dupes at +0.851 / +1.253 s | **0 new attaches** (6 buffer attaches total, all real changes) and hide at **1.984 s** — had a duplicate refreshed the window it would have been ≥ 2.3 s |
| Simulated audio event stream loss is silent | SIGTERM to the fake `pactl subscribe` child | stderr marker `oh-shell audio: event stream lost: pactl subscribe ended` and **0 OSD surface requests afterward**; the shell kept running (degrade, not crash). Simulation only: no physical device was unplugged and no display was removed |
| Idle memory | `/proc/<pid>/smaps_rollup`, 1930 samples @ 50 ms | PSS median **11,876 kB (~11.6 MiB)**, RSS max 17,428 kB — whole shell process, all modules idle |
| OSD marginal cost | samples during and after the 5 shows | PSS peak **12,284 kB** during shows; in the 10 s window after the last hide it sits at ~12,279 kB — a ~0.4 MB delta over the 11,876 kB startup median that **persists** (no return-to-idle observed within the run) |
| Session hygiene | before/after process audit | fake `pkill` and `gammastep` **never invoked**; `wpctl` writes never issued; user's live session (real bar pid, real `pactl subscribe`) untouched; all sandbox processes torn down |

## Spec validation (S1–S3)

| Spec | Verdict | Evidence |
| --- | --- | --- |
| S1 — one floating indicator for volume, mic, brightness | Validated E2E for volume/mic | one surface (`wl_surface@14`, Layer Overlay, `oh-shell-osd`) painted every show; 6 attaches / 5 hides, every window in `[1.5, 2.0)`; bottom-center passive geometry visible in the log (`set_anchor(2)`, `set_margin(0, 0, 16, 0)`, `exclusive_zone(-1)`, `keyboard_interactivity(0)`, empty `set_input_region`); brightness pill E2E-blocked (Limits) — its store/dispatch seam and pixels are pinned by `osd_pipeline::brightness_write_dispatches_to_the_overlay_show`, `brightness_seed_makes_the_first_real_change_trigger` and the `osd_view` harness |
| S2 — reacts to any source without new shortcuts | Validated E2E | every trigger was an **external** change: state-file edits + fake `pactl` events, with zero shell-issued `wpctl` writes in the whole run (`external_mute_via_plain_snapshot_triggers_output_osd` pins the plain-snapshot path; media keys/apps reach the OSD the same way) |
| S3 — surfaces the gammastep brightness the shell manages | Validated at seam level (fake show sink) | the `osd_pipeline` tests drive the free `store_brightness` seam directly and pin exactly three things: the stored value, the armed pending flag (the trailing gammastep-debounce) and the dispatch to a fake `show` sink. They exercise no drag gesture, spawn no gammastep, and the sandbox never executed the spawn path (no drag could be injected, see Limits) |

## Isolation recipe

One private root per session; nothing outside it is written, and the real
session's bar, audio and settings are never touched:

| Piece | Choice | Why |
| --- | --- | --- |
| Compositor | `kwin_wayland --virtual` 6.8.4 | the only local compositor with layer-shell; headless, no real outputs |
| Session bus | `dbus-run-session`, address recorded from inside the session | kwin + tray/notification/MPRIS watchers join a private bus, never the user's |
| `wpctl` fake | state files (`state/sink`, `state/mic`) answer `get-volume @DEFAULT_{AUDIO_SINK,AUDIO_SOURCE}@`; writes logged | deterministic volume/mute state the real parser reads unchanged |
| `pactl` fake | `subscribe` reads a pulse FIFO and emits `Event change on sink/source #N`; startup line `Event … on client #N` confirms readiness while staying below the relevance filter | exercises the real spawn/pump/filter/reap path, including its readiness gate |
| `gammastep`/`pkill` stubs | log-and-exit | safety: the shell's `sh -c 'pkill gammastep; setsid gammastep -b …'` can never touch real processes in the sandbox |
| `niri` fake | `msg …` exits 0; `event-stream` parks with stdout open | the shell hard-fails without a spawnable `niri`; the fake keeps the feed thread quiet |
| Env | private `HOME`, `XDG_CONFIG/CACHE/DATA_HOME`, `XDG_DATA_DIRS`, `XDG_RUNTIME_DIR`, `TMPDIR`, `OH_SHELL_CONFIG` = a copy of the embedded default | config watcher, settings writes and any caches land inside the sandbox |

## Spot check

After any harness run with a timestamper on `WAYLAND_DEBUG=1` output, this
one-liner re-derives the pill's lifecycle from the log alone (surface id
discovered, not assumed):

```bash
L=logs/shell.log; S=$(grep '"oh-shell-osd"' "$L" | head -1 \
  | grep -o 'wl_surface@[0-9]*' | head -1)
paste <(grep "$S.attach(wl_buffer" "$L" | awk '{print $1}') \
       <(grep "$S.attach(<anonymous>" "$L" | awk '{print $1}') \
  | awk '{if ($1 ~ /^[0-9]/) s[++n]=$1; if ($2 ~ /^[0-9]/) h[++m]=$2}
         END { for (i=1; i<=m; i++) { last=0;
                 for (j=1; j<=n; j++) if (s[j]<=h[i] && s[j]>last) last=s[j];
                 printf "window %d: %.3f s\n", i, h[i]-last } }'
```

Each hide pairs with the **latest show before it** (last-change-wins, so a
mid-window switch anchors to the later show). Expected output — 5 windows,
6 shows, every value inside `[1.500, 2.000)` — exactly what the recorded
run reproduces:

```
window 1: 1.914 s
window 2: 1.981 s
window 3: 1.859 s
window 4: 1.897 s
window 5: 1.984 s
```

Startup silence is the absence of any `$S.commit` before the first pulse
marker. The run's raw logs (timestamped protocol log, markers, PSS CSV,
compositor log, `wayland-info` capture) live in the sandbox root
`/tmp/oh-f13-vbench-1798395972/logs/` for as long as `/tmp` keeps them; the
doc carries the decisive excerpts.

Recorded timeline excerpt (phase 1 — **condensed, annotated**: timestamps are
the timestamper's wall-clock seconds, `·` joins requests emitted within the
same tenth of a millisecond, everything after `#` is annotation, not log
text):

```
1798396075.360  get_layer_surface(zwlr_layer_surface_v1@15, wl_surface@14, wl_output@7, 3, Some("oh-shell-osd"))
1798396075.377  set_anchor(2) · set_margin(0, 0, 16, 0) · set_exclusive_zone(-1)
                set_keyboard_interactivity(0) · set_input_region(wl_region@17)   # created, NEVER committed
1798396104.950  (pulse+0.159s) set_anchor(2) · set_margin(0, 0, 16, 0) · … re-asserted
                set_size(168, 44) · wl_surface@14.commit()                       # bufferless: request configure
1798396104.951  <- configure, (2, 168, 44) -> ack_configure(2)
1798396104.968  set_buffer_scale(1) · damage_buffer(0, 0, 168, 44)
                attach(wl_buffer@20) · commit() -> enter(wl_output@7)            # pill painted
1798396106.882  attach(<anonymous>@0, 0, 0) · commit()                           # hidden at +1.914 s
```

## Limits

- **No pixels were captured.** KWin's ScreenShot2 requires portal
  authorization unavailable in the bare session (F12's finding, unchanged);
  behavior is proven by protocol-request evidence — which is exactly the
  lifecycle contract (configure/ack/attach/hide) — plus the pixel harness
  (`osd_view`, 37/37) for what each kind paints. Which pill appeared is
  proven by exclusion: only one device's state moved per pulse, and the
  state machine provably cannot trigger on an unchanged device.
- **Brightness end-to-end is not feasible on this compositor.** The popup
  slider drag is the only brightness trigger (no config key, no keybinding),
  and virtual KWin 6.8.4 exposes **no** `zwp_virtual_pointer_manager_v1`
  (`wayland-info` probe: 0 matches; full global list saved alongside the
  logs) while its input-method-v1 path is keyboard-only. The brightness
  store/dispatch seam, the expiry window and the pill pixels are pinned by
  tests instead; no live brightness run is claimed.
- **Audio event stream loss was simulated, not physical.** Only the fake
  `pactl subscribe` child was killed — the shell's real `StreamLost` path.
  No physical audio device was unplugged, and device availability
  transitions (`wpctl`-reported devices appearing/disappearing) were not run
  live; those stay pinned by `osd::tests::device_loss_is_silent_and_normalizes_stale_fields`
  and `unavailable_to_unavailable_is_not_a_change`.
- **Display removal was not exercised.** The overlay handles a dead surface
  fail-silent (`OsdOverlay::closed()` → shows become no-ops, the state
  machine keeps running), and the OSD surface is created only at startup —
  losing the output hosting the pill means no OSD until the shell restarts.
  Unit-level handling only; no live output-removal run in this round.
- **Revival after stream loss was not re-exercised.** After the fake
  subscriber dies the shell re-baselines the OSD silently (proven E2E);
  respawning the subscriber requires an `AudioCommand::Refresh`, sent when
  the audio panel opens — a pointer gesture, out of reach here. The respawn
  seam (`apply_command → ensure_subscriber`) is unit-pinned.
- **Expiry quantization is by design.** Hiding rides the shared 500 ms
  cadence, so wall-clock windows land anywhere in `[1.5, 2.0)`; the exact
  1.5 s deadline and its once-only firing are pinned by deterministic
  `Instant`-based tests (`osd::tests`), not by wall clock.
- **Show latency includes the 150 ms coalesce window** the audio backend
  deliberately waits to absorb pulse bursts; 0.177 s is the honest end-to-end
  number, not the state machine's own cost.
- **PSS/RSS are the whole shell process** (bar, tray, notifications, media,
  audio backend, niri feed), not the OSD alone; the OSD's own marginal cost
  is the idle↔show delta (~0.4 MB PSS). Sampling is every 50 ms via
  `smaps_rollup`; VmHWM was not used because the sampler outlives phases.
- One machine, one virtual compositor, scale 1: KWin configured exactly the
  requested 168×44 at buffer scale 1; HiDPI geometry (`scale_2_doubles…`,
  `geometry_agrees_with_the_view…`) is pinned by tests, not measured live.
