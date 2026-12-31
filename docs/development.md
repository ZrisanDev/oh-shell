# Development and contributing

Building, tests, benchmarks and measurement reference, moved verbatim
from `README.md`.

## Measuring and diagnosing

### Measure consumption (S1/S24)

```sh
oh-shell-usage 5        # sample CPU over 5 s (default 1)
```

```text
PROCESS          PID     RSS(kB)   PSS(kB)   CPU%
oh-shell          812      29700     24000    0.2
swaybg            904       9700      9700    0.0
pactl             815       2300      2200    0.0
cava             1031       6800      5100    1.4
TOTAL          4 procs      48500     41000    1.6
```

RSS counts shared pages whole; PSS splits them across sharers, so the
TOTAL's PSS is the honest footprint (L42's clean-start numbers came from
this same method). `pactl` here is the shell's single long-lived
`pactl subscribe` child; `cava` the visualizer feed; `oh-launcher`
appears only while its overlay is open.

### Diagnose frame churn (S27)

When a session stutters on hover, two opt-in logs measure it without a
debugger — both are off by default and cost one env lookup per event
when off:

```sh
# one line per strip draw: paint/copy/buf µs, damaged px, pool bytes;
# plus replans (the drawer/toast state that moved), pool swaps and
# layer-surface resize re-asserts
OH_SHELL_PERF_LOG=/tmp/perf.log oh-shell

# the popout/router trace (T11)
OH_SHELL_TRACE_HOVER=1 oh-shell
```

Read the perf log for the S27 signatures: `draw ... full=1` on every
frame of a steady animation means the damage bands are not engaging;
`place`/`pool` lines firing several times a second while idle mean a
morph leg never retires (a same-target re-arm resetting its own start);
a `replan` line per tick with `depths=[0.000,...]` means the churn is
driven by something outside the drawer depths — check `leg=` in the
same line. The F17 S27 scripted run (a virtual pointer over rail, tray,
edges, drawers and toasts in a headless `WLR_BACKENDS=headless` sway)
compared builds on exactly these lines: 26 151 -> 2 222 commits, 9 832
-> 85 layer-surface resizes, 11 789 -> 89 shm pool swaps, idle CPU

## Build from this checkout

On the machine with the checkout (no root needed):

```sh
cd packaging/arch
makepkg -f
# -> oh-shell-0.1.5-1-x86_64.pkg.tar.zst
```

`prepare()` copies the working tree (uncommitted changes included; `.git`,
`target/` and worktrees are skipped) into `src/`, and `build()` runs
`cargo build --release --locked` (makedepend: `rust`, which provides
cargo; the first build may fetch crates from crates.io per `Cargo.lock`).

Release assets — the exact files a GitHub release carries and
`install.sh` downloads — are produced from this checkout with:

```sh
scripts/make-release-assets out/
# -> out/oh-shell-x86_64.pkg.tar.zst
#    out/oh-shell-x86_64.pkg.tar.zst.sha256
```

The package ships: `/usr/bin/oh-shell`, `/usr/bin/oh-launcher`,
`/usr/bin/oh-shell-setup`, `/usr/bin/oh-shell-usage`, the Caelestia preset
at `/usr/share/oh-shell/preset-caelestia-ink.toml` (the same file as
`src/caelestia_ink.toml`), `LICENSE`, `NOTICE` and
`assets/bongocat.LICENSE` under `/usr/share/licenses/oh-shell/`, and this
README under `/usr/share/doc/oh-shell/`.

Runtime dependencies, all declared under their real package names and
verified with `pacman -Si` (extra / cachyos-extra-znver4): `sway`,
`swaybg` and `matugen` (framed-desktop wallpaper and its colour
extraction), `playerctl` (media keys — a hard dependency by explicit
request, S18/L23) and `cava` (visualizer — also a hard dependency by
request, although the shell degrades cleanly without it), `grim` +
`slurp` (the Print screenshot binding), `brightnessctl`, `libpulse`
(provides `pactl`, the volume bindings and the shell's audio watcher) and
`wireplumber` (provides `wpctl`, the shell's first-choice volume
backend), `noto-fonts` and `ttf-cascadia-code` (the preset's fallback and
mono faces). Optional, because the shell falls back cleanly:
`niri` (only for niri sessions — never needed under sway),
`papirus-icon-theme` (richer tray/rail icons over the built-in fallbacks)
and `noto-fonts-cjk` (CJK coverage, at a little resident-memory cost).
One preset face, `Rubik`, is not packaged in the configured repos (AUR
only); `[desktop.fonts] fallback = "Noto Sans"` covers its absence.

Licensing: oh-shell is GPL-3.0-or-later (the `LICENSE` file at the
repository root, shipped in the package); the embedded bongo cat and
the ported design/metrics come from caelestia-dots/shell (GPL-3, commit
`e6457dec207fddd11c43681f66d0d8d982a67e10`) — the attribution and
provenance ship in the package (`NOTICE`, `assets/bongocat.LICENSE`).

## Tests

The installer and the setup tool are exercised headlessly by shell suites
(they never touch the real `$HOME`, network, pacman or sudo):

```sh
bash tests/wallpapers_test.sh   # install.sh inside a temp HOME with fake curl/sudo/pacman
bash tests/sway_setup_test.sh   # oh-shell-setup inside a temp HOME/XDG_CONFIG_HOME with a fake sway
```

The wallpapers suite asserts the fresh-install extraction, that existing
images win, the `OH_SHELL_NO_WALLPAPERS=1` opt-out, the warn-only contract
for checksum, download and unsafe-path failures, that the wallpapers still
install when `oh-shell-setup` fails (with the exit status unchanged), and
that a missing `oh-shell-setup` still exits 1. The setup suite rejects any
`bindsym` flag outside sway's valid set, asserts that a real config error
(the probe passes, the config fails) stops the run and rolls it back,
asserts that a seat-less environment (even the probe's empty config fails)
skips validation and KEEPS the edits, and asserts the wallpapers folder
contract (created by apply, absent after a dry run, kept with its files by
`--revert`).

The rest of the suite is Rust (`cargo test`); a read-only wallpaper
diagnostic over the real folder is
`cargo test -- --ignored --test-threads=1 real_wallpaper_corpus`
(soft-skips on a machine without the folder).

## Repository layout

| Path | Contents |
|------|----------|
| `src/` | the shell (`oh-shell`), the launcher (`oh-launcher`), the embedded configs (`default_config.toml`, `caelestia_ink.toml`) |
| `scripts/` | `oh-shell-setup`, `oh-shell-usage`, `make-release-assets`, benchmarks |
| `packaging/arch/` | the `PKGBUILD` (builds from this checkout: `makepkg -f`) |
| `install.sh` | the one-command installer |
| `docs/` | per-feature benchmark evidence (`f*-benchmark.md`), `spike/`, the framed-desktop implementation reference (`desktop-reference.md`) and the architecture/status notes (`status-and-architecture.md`) |
| `tests/` | headless shell suites and Rust integration tests |
| `assets/` | the bongo cat asset and its license |

The frozen first-phase stack, the compositor-IPC positioning (how
`SWAYSOCK`/`NIRI_SOCKET` select the backend, and why sway needs no `niri`
binary) and the per-phase status chronicle live in
[docs/status-and-architecture.md](status-and-architecture.md).

Release assets — the exact files a GitHub release carries and `install.sh`
downloads — are produced from this checkout with
`scripts/make-release-assets out/` (see above). Performance methodology
and per-feature numbers live in `docs/f*-benchmark.md`.

