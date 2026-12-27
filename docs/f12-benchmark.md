# F12 Benchmark — app launcher

Evidence for the F12 launcher (`oh-launcher`, 3407 lines across
`src/bin/oh-launcher/`) at commit `7694f37` (T1–T4 landed). Unlike F11, this
round **runs the release binary end-to-end on a real compositor** — virtual
KWin 6.8.4 (`kwin_wayland --virtual`) — without touching the user's session:
private `/tmp` root for `HOME`/`XDG_*`, a private `dbus-run-session` bus, a
private `XDG_RUNTIME_DIR` socket, and a fixture catalog of exactly two benign
desktop entries. Key input is injected over Wayland itself (KWin's
input-method-v1 connection), so search typing, Enter-launching and Escape are
exercised for real, including the `gio launch` child process. Measured:
open-memory (RSS/PSS), all four dismissal paths, full-suite time under a
private `TMPDIR`, and binary size.

## Quick path (reproduce everything)

```bash
cargo build --release --bin oh-launcher
TMPDIR=<private> cargo test                       # 518 passed, 0 failed
ls -l target/release/oh-launcher                  # 3,883,008 bytes

# isolated Wayland session (full harness: /tmp scripts, see "Isolation")
kwin_wayland --virtual --socket wayland-f12 \
    --inputmethod "$RT/bin/im-keys $RT/im-cmds"   # private key injector
WAYLAND_DISPLAY=wayland-f12 XDG_*=<private> target/release/oh-launcher
# ... type "marker", Enter -> fixture runs; Escape -> exit 0
```

## Results

| Evidence | Source | Result |
| --- | --- | --- |
| Full suite | `TMPDIR=<private> cargo test` | **518 passed; 0 failed** (46 `oh-launcher` + 424 bar + 48 `launcher_view`); libtest 0.31 + 2.55 + 0.42 s, wall 4.8 s incl. any rebuild |
| Release binary size | `ls -l target/release/oh-launcher` | **3,883,008 bytes (3.70 MiB)**, stripped (fat LTO, `opt-level = "s"`) |
| Open launcher, idle | `/proc/<pid>` sampling, 67 samples over 3.6 s | **RSS 14,888 kB (14.5 MiB) · PSS 7,470 kB (7.3 MiB)** — identical in every sample (flat, no drift) |
| Peak during search + launch | `enter` scenario max | RSS 16,092 kB (15.7 MiB) · PSS 8,696 kB (8.5 MiB) |
| Peak during failed search | `noop` scenario max | RSS 15,824 kB · PSS 8,253 kB |
| Escape dismissal | `rss` scenario | exit code **0**, no fixture launched |
| Enter launches selected entry | `enter` scenario | marker fixture ran (pid recorded), launcher exit **0** |
| Enter with no results is a no-op | `noop` scenario | launcher **stayed open** after Enter, then Escape → exit 0 |
| Compositor close dismisses | SIGTERM to kwin while open | launcher exit **0** on its own |
| Session hygiene | `ps` before/after, private `TMPDIR` | zero stray kwin/dbus-daemon/im-keys/launcher processes; fixture TMPDIR self-emptying |

Idle memory sits right next to the bar's headline number (F6: 15.9 MB one
bar) while the launcher draws a 480×480 overlay with a full catalog pass —
and costs nothing when closed, because the process **only exists while open**.

## End-to-end behavior matrix

Every row ran on virtual KWin with the launcher holding exclusive layer-shell
keyboard focus; keys arrived as real `wl_keyboard` events forwarded by KWin.

| Scenario | Keys injected | Observed |
| --- | --- | --- |
| Idle measure | *(none)* | 67 RSS/PSS samples all equal — the on-demand loop sleeps in `blocking_dispatch`, zero wakeups |
| Search + launch | `marker` + Return | catalog search narrowed to `OH F12 Marker`; `gio launch` spawned the fixture; launcher exited 0 |
| No-results guard | `zzz` + Return | Enter did **not** dismiss (no selection → no-op); Escape dismissed |
| Escape | Return-less Escape | immediate dismiss, exit 0, nothing launched |
| Focus/peer loss | compositor SIGTERM | self-dismiss, exit 0 |

The search proof is rigged against false positives: the private catalog holds
**two** entries, `OH F12 Decoy` (sorts first alphabetically) and
`OH F12 Marker`. A blank query would launch the decoy; only a working search
selects the marker — and the decoy was never launched.

## Isolation recipe

One private root per session, nothing outside it is read or written by the
launcher (system font/icon dirs are read as usual system data):

```bash
RT=/tmp/oh-f12-vbench                 # 0700
# HOME, XDG_CONFIG_HOME, XDG_CACHE_HOME, XDG_DATA_HOME, XDG_DATA_DIRS,
# XDG_RUNTIME_DIR, TMPDIR all point inside $RT; XDG_DATA_DIRS has ONLY the
# fixture applications dir -> catalog = exactly the two fixtures.
dbus-run-session -- kwin_wayland --virtual --socket wayland-f12 \
    --inputmethod "$RT/bin/im-keys $RT/im-cmds"
```

| Piece | Choice | Why |
| --- | --- | --- |
| Compositor | `kwin_wayland --virtual` 6.8.4 | the only compositor on this machine with layer-shell; headless, no real outputs |
| Session bus | `dbus-run-session` | kwin + gio talk D-Bus; the user's bus is never joined |
| Key injection | custom `im-keys` (291-line C client, hand-rolled wire protocol) over KWin's **input-method-v1** private socket | see below |
| Launch fixture | `Exec=` script that records its pid into the private root and exits 0 | benign, verifiable, no window/session effects |

### Why not wtype (and what `im-keys` does)

`wtype` needs `zwp_virtual_keyboard_manager_v1`, which **KWin 6.8 does not
implement at all** (the interface string is absent from `libkwin.so`;
wtype fails with «Compositor does not support the virtual keyboard
protocol»). KWin does implement `zwp_input_method_v1`, so `im-keys` binds
that global on the private input-method connection (`--inputmethod`), waits
for `activate`, and sends `keysym`/`commit_string` requests on the context.
KWin converts those into normal key presses for the keyboard-focused client
(`InputMethod::forwardKeySym` — press + release through the live keymap), so
the launcher receives genuine `wl_keyboard` events with correct utf8. A
D-Bus call arms the context once the launcher is up:
`busctl --user call org.kde.KWin /VirtualKeyboard org.kde.kwin.VirtualKeyboard forceActivate`.

### Honest scoping of the memory rows

- RSS/PSS are the **launcher process only** (`VmRSS` + `smaps_rollup::Pss`,
  sampled every 50 ms); the `gio` child and the fixture are separate
  processes, not included.
- Samples read the exact per-pid counters, not interpolations; the idle row
  is flat because the process is parked in a blocking Wayland dispatch, not
  because of sampling luck.
- The launch-time peak is one sample window around a launch of a trivial
  fixture; a heavy real app's spawn would be gio's cost, still outside the
  launcher's own numbers.

## GIO requirement

Launching is delegated, never reimplemented: the selected entry's **absolute
`.desktop` path** is handed to `gio launch <path>` (one literal argv element,
no shell). Consequences for users:

- `gio` (glib ≥ 2.90.3 tested; any reasonably recent distro has it) must be
  on `PATH`. If it is missing, the launcher shows
  «no executable `gio` found on PATH» in the view banner instead of failing
  silently, and stays open.
- GIO owns desktop-entry semantics (`DBusActivatable`, `Terminal`,
  workdir resolution); oh-launcher never parses `Exec=` or spawns apps
  itself.
- The launcher never waits for the launched app: gio's exit (bounded 5 s,
  then killed) is the only thing awaited.

## Usage

```bash
cargo build --release --bin oh-launcher
./target/release/oh-launcher        # opens centered, takes the keyboard
```

Keys: type to search (relevance-ranked name/id/generic/keywords), `↑`/`↓`
select, `Enter` launches, `Esc` closes; focus loss or the compositor closing
the layer also close it. The process exits when it closes — there is no
daemon to manage.

### Optional Niri binding

```kdl
// ~/.config/niri/config.kdl
binds {
    Mod+D { spawn "oh-launcher"; }
}
```

Niri spawns the binary on demand; the overlay maps centered on the focused
output's layer, and the process is gone again on Escape/launch.

## Limits

- One machine, one virtual compositor: no real GPU compositing, no
  multi-output or HiDPI interplay was exercised (HiDPI *rendering* is pinned
  by unit tests, not measured live here).
- Key input arrives via the input-method fake-key path — identical
  `wl_keyboard` events, but not a physical keyboard; repeat/typing-speed
  behavior under a real keyboard is untested.
- No screenshots were captured (KWin's ScreenShot2 requires portal
  authorization unavailable in the bare session); behavior is proven by
  process/exit/fixture evidence, not pixels.
- The isolated catalog has two fixtures; real-system catalog size and
  search latency across hundreds of entries are pinned by unit tests only,
  not re-measured live.
- Suite timing is from one timed run (wall includes any incremental rebuild;
  the three libtest times are the honest execution cost). The suite ran
  once more afterward only to capture per-target rows — identical pass
  counts.
- No live verification on the user's actual niri session was performed, by
  design of this round: no real apps, config, or input devices were touched.
