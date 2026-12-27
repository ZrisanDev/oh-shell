# F11 Benchmark — media player

Evidence for the F11 media player at `4debd0d` (T1–T4 landed, clean tree):
the MPRIS backend (`src/media.rs`), the bar island (`src/media_ui.rs`),
on-demand artwork (`src/artwork.rs`), and the control-center card
(`src/media_panel.rs` + panel wiring). Like F10, this round runs WITHOUT a
compositor and WITHOUT touching real players, audio, network, or user
config: D-Bus integration is exercised against **real `dbus-daemon`
instances on private per-test buses with synthetic fake players**, artwork
transport through the injected `ArtworkFetch` seam. What is actually
measured: suite results, isolated test-process peaks, release binary size,
and a headless fail-fast cold start of the release binary. What is NOT
claimed: RSS/CPU of the running bar (needs a live compositor — pending
live pass, see the end).

## Quick path (reproduce everything)

```bash
cargo check                      # 0 errors, 28 warnings
cargo test                       # ×3: 418 passed each
cargo test media                 # ×3: 80 passed each
cargo test artwork               # ×3: 56 passed each
cargo build --release            # then: ls -l target/release/oh-shell
env -u WAYLAND_DISPLAY -u SWAYSOCK -u NIRI_SOCKET \
    -u DBUS_SESSION_BUS_ADDRESS OH_SHELL_CONFIG=/dev/null \
    target/release/oh-shell      # fail-fast cold start (headless)
```

## Results

| Evidence | Source | Result |
| --- | --- | --- |
| Full suite | `cargo test`, 3 consecutive runs | 418 passed; 0 failed; 2.52 s / 2.52 s / 2.50 s |
| Media stack, all F11 tests | `cargo test media`, 3 runs | 80 passed; 0 failed; 2.02 s each |
| Artwork suite | `cargo test artwork`, 3 runs | 56 passed; 0 failed; 0.41 s each |
| Compiler | `cargo check` | 0 errors, 28 warnings (= F10/F11 historical baseline) |
| Release build | `cargo build --release` | 0 errors, 28 warnings, 43 crates |
| Release binary size | `ls -l target/release/oh-shell` | **11,840,736 bytes (11.3 MiB)**, stripped (lto = fat, codegen-units = 1) |
| Release binary, headless cold start | fail-fast run above | exit 1 in **24 ms** at **peak RSS 1056 kB** — «Could not find wayland compositor» |

Filter decompositions (pinned via `cargo test media -- --list`): the 80
media matches are 27 backend + 12 island (`media_ui`) + 10 card
(`media_panel`) + 18 pipeline + 6 render + 6 layout + 1 config gating.
The `artwork` filter's 56 = the 49 `artwork::tests` **plus** 7 T4
cross-module tests whose names contain "artwork" (4 `artwork_plan`,
2 pipeline, 1 render) — the artwork suite itself is unchanged since T3b.

## Spec validation (S1–S5)

| Spec | Verdict | Pinned by |
| --- | --- | --- |
| S1 — MPRIS over D-Bus | Validated | 27 `media::tests`, each on its own private `dbus-daemon` with `#[zbus::interface]` fake players: discovery + commands (`backend_discovers_a_running_player_and_executes_commands`), two players routed independently, owner-safe replacement (`commands_never_reach_a_replacement_player`), late players, hyphenated bus names, delayed export, reconnect/backoff/cancellation, shutdown termination (idle, dead bus, before subscription) |
| S2 — dynamic island, hidden when idle | Validated | `media_slot_without_playback_is_identical_to_a_config_without_it` (idle bar byte-identical to a module-less config), paused players retained but draw the idle bar, `Lost` clears a dead bus's stale song, width fitting/omission, 40-char bound, per-output frames at genuinely different widths |
| S3 — artwork + prev/play/next | Validated | 49 `artwork::tests` (L11 source policy, private-range screening at every hop, redirect discipline, header-first bounds, JPEG+PNG, local `O_NOFOLLOW`, generation/supersession/queue caps) + `play_pause_respects_capabilities`, `transport_commands_target_the_exact_rendered_card` |
| S4 — control-center card | Validated | 10 `media_panel` tests + 6 render tests (card geometry/hit-tests/reserved surface, artwork + placeholder draw, column-fitted texts) + pipeline integration: request once per source, supersede clears the old image, cancel on close/missing source, loader created once with a monotonic generation, press snapshot binds only on submitted host frames |
| S5 — MPRIS independent of audio | Validated | Structural: zero code-level imports between the media stack and `audio.rs` (every "audio" mention in `media.rs`/`media_ui.rs` is a doc comment; `media_panel.rs` and `artwork.rs` contain none; `audio.rs`'s only "media" matches are the substring inside "immediately"). The whole media suite runs with no audio fake touched; the card renders over disabled volume/mute rows exactly as F10 draws them |

## Media-path resource bounds (enforced constants, pinned by tests)

These are enforced caps verified by tests, not load measurements:

| Bound | Value | Where |
| --- | --- | --- |
| MPRIS signal queue | 256 slots | `SIGNAL_QUEUE` — signals coalesced, never unbounded |
| Failure reasons | ≤ 200 chars | `REASON_LIMIT` — `failure_reasons_are_bounded` |
| Reconnect backoff | 100 ms slices, cancellation-checked | `BACKOFF_STEP` — `backoff_is_bounded_and_resets`, `reconnect_backoff_respects_cancellation` |
| Polling | none | the watcher blocks on the signal queue; idle watcher terminates (`drop_terminates_an_idle_watcher`) |
| Command cost | 1 bounded owner-verification round trip + 1 call (timeouts 5 s prod / 2 s test) | `commands_never_reach_a_replacement_player` |
| Artwork URL | ≤ 2048 chars | `MAX_URL_CHARS` |
| Artwork transfer | ≤ 4 MiB | `MAX_BYTES` — oversize rejected before/at read |
| Artwork decode | ≤ 4096 px per side, ≤ 4 M px, ≤ 16 MiB RGBA | `MAX_DIMENSION`/`MAX_PIXELS` — dimensions read from the image header BEFORE decode |
| Artwork fetch budget | 10 s cumulative across all hops, ≤ 3 redirects | `FETCH_BUDGET`/`MAX_REDIRECTS` — slow terminal fetches fail `TooSlow` |
| Artwork queue | 4 pending, latest wins | `PENDING_CAP` — `rapid_supersession_runs_only_the_latest_request` |
| Island text | ≤ 40 chars + fitted to actual width | `media_text_truncates_at_the_shared_bound`, `media_island_fits_the_actual_available_width` |
| Card texts | fitted to the measured column width | `media_card_texts_fit_the_measured_column` |
| Frame cost of artwork | `Arc` pixel share — a frame clone is a refcount bump | `MediaCardModel` manual `Debug` (dims only) / `PartialEq` (pointer) |
| Open-panel canvas | width × (bar_height + 290) × scale² × 4 bytes while open | formula, not a measurement; released on close by the pool shrink (F8/F10 accounting) |

## Isolated process resource use (test harness, honestly scoped)

Method: this sandbox has no `/usr/bin/time`, so peak RSS was read from the
kernel's `VmHWM` high-water mark (`/proc/<pid>/status`) by a polling loop
while each process ran — exact if sampled before exit, which the ≥ 400 ms
runs guarantee. Runs are the compiled test binary directly (no cargo
overhead), one process per run:

| Process | Peak RSS | Wall |
| --- | --- | --- |
| Full test suite binary | 82,932 kB (~81.0 MiB) | 2570 ms |
| `media` filter run | 52,352 kB (~51.1 MiB) | 2051 ms |
| `artwork` filter run | 40,876 kB (~39.9 MiB) | 419 ms |
| Release binary, headless fail-fast start | **1056 kB (~1.0 MiB)** | **24 ms** |

Scope honesty: these peaks are the **test harness process** — the libtest
binary with its parallel test threads and in-process fixtures — not the
running bar. The private-bus `dbus-daemon` children are separate OS
processes whose memory is **not** included. The release-binary cold start
is a genuine measurement of the shipped binary, but only of its
fail-fast startup path (config resolve → Wayland connect fails → exit):
it bounds the pre-compositor footprint, nothing more. Hygiene after the
battery: `dbus-daemon` process count identical before/after (the user's
session bus only — zero test strays; Drop kills daemons), and no
`/tmp/oh-shell-artwork-*` fixture leftovers (self-cleaning `TempDirGuard`).

## Live verification

Pending, by design of this round: no compositor ran, so there is no RSS/CPU
sampling of a real bar playing real MPRIS media, no real cover-art
download, no `scripts/benchmark.sh` pass, and no human click-through of the
card against Spotify/Firefox/mpv. The F9 protocol (`/proc` sampling on a
live output, `dbus-run-session` with a copy of the daily config) applies
unchanged when a live pass is wanted.

## Limits

- One machine; suite timings are debug test binaries (the release build was
  measured for size and cold start only, never run connected).
- The D-Bus layer is real (`dbus-daemon` + zbus client) but the players are
  synthetic fakes — real players may emit signal shapes the fakes don't.
- No network was touched: artwork transport bounds are code-pinned through
  the `ArtworkFetch` seam, not measured against real servers; real TLS
  (rustls + bundled webpki roots) compiles into the release binary but never
  executed here.
- The open-panel canvas number is a formula bound, not an allocation
  measurement; bar RSS/CPU attribution needs the pending live pass.
- Peak-RSS sampling could in principle miss a spike shorter than one poll
  (50 ms); `VmHWM` itself is kernel-maintained and never decreases, so all
  reported peaks are exact readings, not interpolations.
- S5's independence is structural evidence (imports, suite isolation,
  disabled-rows rendering); a run where MPRIS misbehaves *because of* the
  audio backend would need a live system to rule out.
