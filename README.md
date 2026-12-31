# oh-shell

A Quickshell-like desktop shell toolkit for Wayland, written in Rust, designed
for a tiny footprint (target: ≤15MB idle at feature parity, benchmarked per
feature — vs Quickshell's 150–300MB).

Frozen first-phase stack: `smithay-client-toolkit` (layer-shell, Wayland-only),
`calloop`, software rendering with `tiny-skia` + `cosmic-text` + FreeType
hinting, damage-tracked drawing. Declarative **TOML authoring** is the
authoring surface (modules/slots/tokens/expressions — no compiler, instant
reload planned). Push over poll; no animations by default; single process.

**Positioning**: Quickshell-visuals, waybar-config-simplicity, a footprint
nobody else measures per feature. niri and sway (F17: the backend is
selected by the environment — `SWAYSOCK` set means sway's i3 IPC, else
`NIRI_SOCKET` means niri; with neither the bar still runs, one log line,
no workspace data). F17 T20: under niri everything compositor-bound —
event stream, the startup snapshot, the logout action — rides the
socket directly as JSON lines: no `niri msg` child process at all,
and no `niri` binary is required under sway either.

**Status**: F6 complete — **auto-hide**: a bar collapses to a 4px reveal
strip while the focused window spans the full width of its monitor and
comes back on hover (opt-in: `[behavior] auto_hide = true`); every
output can enable/disable its own bar from the settings panel's
"Monitores" section (live, no restart). Plus everything from F5:
**one bar per connected output** with hotplug, per-output focused-app
islands, and the compositor event stream consumed as **typed events**
(one startup snapshot, zero subprocess re-querying — niri's JSON lines
straight off `$NIRI_SOCKET` with no `niri msg` child at all, F17 T20,
or sway's binary i3 protocol mapped onto the same types: sway `visible`
is the per-output active flag, the tree's focus-stack head supplies each
workspace's active window, XWayland `window_properties.class` is the
app-id fallback, and the full-width auto-hide rule reads tiled node
rects — floating windows never hide the bar). A missing or unreachable
compositor IPC degrades to one log line; the shell keeps running. F4
still stands: TOML
rendering with **live reload**, tray with SVG icons and DBusMenu
menus, opt-in notifications v1, and the settings panel from the clock
popout. Idle footprint **15.9MB one bar / 16.4MB two bars / 0.00%
CPU** (see `docs/f6-benchmark.md`; F11 media in `docs/f11-benchmark.md`,
F5 in `docs/f5-benchmark.md`, F4 in `docs/f4-benchmark.md`, earlier in
`docs/` and `docs/spike/`). Next:
F7 — deep chips (urgency, window counts), per-output TOML, overview.
See `odd/tasks/f6-auto-hide.md`.

Separate from the bar, the **F12 app launcher** (`oh-launcher`) ships as a
second binary: an on-demand search overlay that exists only while it is
open — idle footprint **14.5MB RSS / 7.3MB PSS, 0.00% CPU**, closed by
Escape, a launch, focus loss or the compositor (see `docs/f12-benchmark.md`
and the App launcher section below).

## Install

On any Arch-based system with pacman on x86_64 (developed on CachyOS
with sway), one command:

```sh
curl -fsSL https://raw.githubusercontent.com/ZrisanDev/oh-shell/main/install.sh | sh
```

**Update:** re-run the same `curl` command above, then restart the
shell (`pkill -x oh-shell; swaymsg exec oh-shell`); your `config.toml`
is kept.

Piping runs whatever `main` serves, so prefer looking at
[install.sh](install.sh) first — the manual install below is the fully
inspectable alternative.

The installer refuses to run as root and on systems without pacman or
that are not x86_64, downloads `oh-shell-x86_64.pkg.tar.zst` plus its
`.sha256` from the latest GitHub release into a temp dir (removed on
exit), verifies the checksum and aborts on a mismatch, installs the
package with `sudo pacman -U` — pacman's confirmation prompt reads the
terminal, never the pipe — and finally runs `oh-shell-setup` as your
user (see "Set up" below). Then, if your `~/oh-shell/wallpapers` still
holds no image, it installs the wallpaper pack for you: it downloads
`wallpapers-laptop.tar` plus its `.sha256` from the
[`wallpapers-v1` release](https://github.com/ZrisanDev/oh-shell/releases/tag/wallpapers-v1)
(a flat tar of JPGs, ~20 MB), verifies the checksum, refuses any
member whose path would escape the folder, and extracts it there
without ever overwriting an existing file. The step is best-effort — a
download, checksum or extraction problem only warns and the install
continues — and if `oh-shell-setup` itself fails (say, the sway
validation aborts on an existing install), the wallpaper step still
runs and the setup's exit status is raised at the end, unchanged.
Three environment overrides:

- `OH_SHELL_VERSION=0.1.0` — install tag `v0.1.0` instead of the latest
  release;
- `OH_SHELL_NO_SETUP=1` — skip the `oh-shell-setup` step;
- `OH_SHELL_NO_WALLPAPERS=1` — skip the wallpaper pack download and
  extraction.

The installer is exercised headless by
`bash tests/wallpapers_test.sh`: it runs `install.sh` inside a temp
`HOME` with fake `curl`/`sudo`/`pacman`/`oh-shell-setup` on `PATH` and
the release assets as local fixture files (never the real network,
pacman, sudo or `$HOME`), asserting the fresh-install extraction, that
existing images win, the `OH_SHELL_NO_WALLPAPERS=1` opt-out, the warn-only
contract for checksum, download and unsafe-path failures, that the
wallpapers still install when `oh-shell-setup` fails with the exit
status unchanged, and that a missing `oh-shell-setup` still exits 1.

### Manual install

Download both assets from the
[latest release](https://github.com/ZrisanDev/oh-shell/releases/latest)
and install by hand:

```sh
sha256sum -c oh-shell-x86_64.pkg.tar.zst.sha256   # must print ... OK
sudo pacman -U oh-shell-x86_64.pkg.tar.zst
oh-shell-setup
```

### Uninstall

```sh
oh-shell-setup --revert     # restores the pre-setup sway config (see below)
sudo pacman -R oh-shell
```

### Build from this checkout

On the machine with the checkout (no root needed):

```sh
cd packaging/arch
makepkg -f
# -> oh-shell-0.1.4-1-x86_64.pkg.tar.zst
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

### Set up (per user, no root)

```sh
oh-shell-setup          # apply (idempotent)
oh-shell-setup --dry-run
oh-shell-setup --revert
```

The setup command, as the desktop user:

1. writes `~/.config/oh-shell/config.toml` **only if absent**: the
   Caelestia framed desktop (`[desktop] enabled = true`),
   `[notifications] enabled = true` (the shell's own daemon replaces
   mako/dunst, S19) and `[dashboard] weather = true` with
   `weather_city` derived from the system timezone — `/etc/localtime`
   `America/Lima` → `"Lima"` (S17; the same rule the shell itself
   applies). An existing config is never touched. The preset's rail
   `dashboard` button is turned on so the Dashboard tab (weather,
   bongo) is reachable.
2. creates `~/oh-shell/wallpapers` (S26) — the default folder the
   `>wallpaper` carousel scans. Setup itself creates it empty: no
   image ships in the package or the repo, the images are yours —
   copy JPEG or PNG files into it (an archive extracts straight there,
   e.g. `tar -xf mis-wallpapers.tar -C ~/oh-shell/wallpapers`), or let
   the installer do it: after setup it fills this same folder from the
   `wallpapers-v1` release's wallpaper pack when the folder holds no
   image yet (`OH_SHELL_NO_WALLPAPERS=1` skips it; images already
   there always win). While the
   folder holds no image the shell falls back to the old default
   `~/Pictures/Wallpapers`, so an existing setup keeps working; a
   configured `[desktop.launcher] wallpapers_dir` always wins. The
   folder is never removed — not even by `--revert` — so your images
   always survive.
3. writes `~/.config/oh-shell/sway.conf`, the managed include:
   `exec oh-shell`; media keys `XF86AudioPlay/Pause/Next/Prev/Stop` via
   `playerctl` (the shell follows the state for its OSD); volume and
   mute via `pactl` (or `wpctl` when pactl is absent); brightness via
   `brightnessctl`; `Print` = region screenshot with `grim` + `slurp`
   saved to `~/Pictures/Screenshots/`; and `bindsym $mod+d exec
   oh-launcher`.
4. appends an `include ~/.config/oh-shell/sway.conf` line at the very
   end of `~/.config/sway/config` (seeding that file from
   `/etc/sway/config` first if you had none). Sourced last, the include's
   bindings replace matching defaults — the default lines themselves are
   not edited for this. Every generated binding carries sway's
   `--no-warn` flag, so a key your config (or the distro default) already
   binds — typically `Mod4+d`, `Print` and the media/volume keys — is
   **overridden silently**: sway reloads without the `overwriting
   binding` swaynag warning. If you preferred your own bindings for
   those keys, `oh-shell-setup --revert` restores the pre-setup state.
5. neutralises, by **commenting with a `# oh-shell-neutralised:` tag
   (never deleting)**, the `exec`/`exec_always` lines that start
   `mako`/`dunst` and sway's default `bar { }` block(s), so the shell's
   notifications (S19) and its bar/desktop are the only ones shown.
6. validates with `sway -C` when sway is installed AND this environment
   can actually run it: some sway builds initialise a wlroots
   seat/backend even for check-only validation, so from a seat-less
   context (tty-less SSH, CI, another compositor session) they die with
   "[libseat] No backend was able to open a seat" / "Unable to create
   backend" before ever judging the config. Validation therefore runs
   headless (`WLR_BACKENDS=headless`, no seat, no windows) and a probe
   on a known-good empty config decides whether `sway -C` works here at
   all: if the probe fails, validation is skipped with a clear note and
   the run KEEPS its edits — an environment failure is never treated as
   an invalid config. If the probe passes but the config still fails,
   the run stops with exit 2, prints sway's errors and rolls its sway
   changes back from the backups it took (edited configs restored
   byte-identical, files it created removed, no state record), then
   asks you to fix the config problem and re-run.

Every edit of an existing file is preceded by a timestamped backup under
`~/.config/oh-shell/backups/<UTC>/`; a second run changes nothing and
takes no backups; `--revert` restores the pre-setup state (backing up the
current files first), removes the managed files and the state record —
and never touches `~/oh-shell/wallpapers`.
Uninstall is `oh-shell-setup --revert` plus `sudo pacman -R oh-shell`.

The generated bindings only ever use flags from sway's real option set
(`--locked` and `--no-warn` here; sway-bind(5) has no `--repeat` — key
repeat is the default and only `--no-repeat` turns it off). The setup is
exercised
headless by `bash tests/sway_setup_test.sh`: it runs `oh-shell-setup`
inside a temp `HOME`/`XDG_CONFIG_HOME` with a fake `sway` on `PATH`,
rejects any `bindsym` flag outside sway's valid set, asserts that a
real config error (the probe passes, the config fails) stops the run
and rolls it back, asserts that a seat-less environment (even the
probe's empty config fails) skips validation and KEEPS the edits, and
asserts the wallpapers folder contract (created by apply, absent after
a dry run, kept with its files by `--revert`); it never touches the
real `~/.config` and soft-skips its sway-absent scenario on a machine
that really has sway.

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
99.3% -> 1.0% after interaction.

## Configuration

oh-shell reads a TOML document: the embedded Tokyo Night default, or
`OH_SHELL_CONFIG` (typically `~/.config/oh-shell/config.toml`). Without
the env var, that same home config loads at startup when the file
exists — it is the settings panel's own fallback target, so a choice
made there survives a restart — and the embedded default applies when
it does not. A broken file never exits the shell: it logs the error and
degrades to the embedded default. The file
**live-reloads**: save it and the bar redraws instantly — a broken file
keeps the running bar and logs the parse error, no restart ever.
Don't want to hand-edit? Click the clock to open the popout, then the
**gear button**: a settings panel (themes, sliders, toggles — shape,
spacing and typography included, plus the **Estilo** shell-style switch
between the classic bar and the Caelestia framed desktop) that edits
this same file in place — your comments survive. The panel opens from
both styles: the popout's gear on the bar, the rail's settings gear on
the framed desktop — every time, not just once: closing the framed
sheet parks its layer surface at 1×1, and the next open re-arms the
compositor's configure handshake with the sheet's complete creation
state (an unmap makes the compositor forget a layer surface's entire
pending state — geometry AND the layer itself — so the re-arm
re-asserts layer, anchor, margins, exclusive zone and keyboard
interactivity before committing; committing the bare defaults there
would be the "width 0 requested without setting left and right
anchors" protocol error, and skipping the layer would reopen the
panel at the Background default, under the windows). Every
layer-surface commit in the shell goes through one gate
(`commit_checked`) that refuses exactly that class instead of dying.

```toml
[tokens]                # theme values every module can reference
bg = "#1a1b26"
accent = "#7aa2f7"

[module.tray]
type = "tray"
icon_size = 18          # px per item icon
menu = true             # right-click opens the item's DBusMenu popup
                        # set false if you never use it (default: true)

[[slot]]                # one island per slot, laid out left to right
modules = ["workspaces"]
```

Modules: `workspaces`, `focused_app`, `clock`, `notifications`, `audio`,
`media`, `tray`. Notifications are opt-in — `[notifications] enabled =
true`, also the **Notificaciones** toggle in the settings panel — and
skipped politely if another daemon already owns the bus name.

### System tray and other watchers

The tray adapts to whoever owns `org.kde.StatusNotifierWatcher` on the
session bus. If nobody does, oh-shell serves the watcher itself. If
another process owns it (kded6 in a Plasma session, for example),
oh-shell registers as a `StatusNotifierHost` under
`org.kde.StatusNotifierHost-<pid>` and follows that watcher's item list
instead of fighting for the name. Ownership changes in either direction
are picked up without a restart, and the items already known are carried
across, because tray applications are not required to re-register with a
new watcher. A registration that reappears under a different bus key is
shown once, never twice. D-Bus offers no way to enumerate items that
never registered with any watcher, so such an application appears when
it registers (or when its watcher is snapshotted).

### Themes

The settings panel's **Tema** grid carries six built-in presets: Tokyo
Night (the default), Catppuccin Mocha, Gruvbox Dark, Nord, Rosé Pine and
the light paper-and-ink **Caelestia Ink** (its palette comes verbatim
from Caelestia's ink theme). Clicking a swatch rewrites only the theme
tokens in your config — comments, fonts and geometry survive — and the
live reload repaints the bar, popout, panels and OSD in the new palette.
Presets swap palette colors only: your geometry and typography tokens
stay exactly as you set them.

### Shape, spacing and typography

The panel's **Apariencia** sliders write the same tokens the bar reads,
and the live reload repaints on every write:

- **Redondeo de islas** (`[tokens] pill_radius`, 0–15) — corner rounding
  of the bar islands: 0 gives square blocks, 15 the full-height pill.
- **Espacio entre chips** (`[tokens] chip_gap`, 0–12) — the spacing
  between workspace chips; the island widens as the gap grows.
- **Altura de línea** (`[tokens] line_height`, 10–24) — the text line
  box: it retypesets wrapped notification banners (line pitch and
  banner height). Lists with fixed row layouts — the notification
  center rows, the OSD detail line — keep their geometry; the bar's
  single-line labels stay vertically centered regardless.
- **Tamaño de fuente** (`[tokens] font_size`, 10–16) — the label size
  shared by the bar, popout and panels.

Bar and tray geometry (`[bar] height`/`gap`, `[module.tray] icon_size`)
keep their existing sliders in the same section.

### Shell style (Estilo)

The panel's **Comportamiento** section leads with **Estilo: Escritorio
Caelestia** — the shell style switch. On, the shell swaps the classic
horizontal bar for the framed Caelestia desktop; off, back to the bar.
The same section carries the **Gato bongo** toggle (F17 T12): the
dashboard media card's bongo cat, on by default, persisted through
`[dashboard] bongo_cat` (see the `[dashboard]` section).
The switch is live: the write goes through the same live reload as any
other edit, retiring or recreating the surfaces in place, and the
choice persists in your config without losing comments.

The writer is layout-aware: a config with no `[desktop]` table gains the
shipped preset's real Caelestia layout — rail groups, frame, motion and
fonts (`src/caelestia_ink.toml` is the single source; the injected block
is sliced verbatim from it) plus declarations for any rail module the
config lacked, so the candidate always evaluates. Colors are never
touched. An existing `[desktop]` table is kept and only `enabled`
flips; turning off with no table writes nothing (it is already off).
With no config file, the panel behaves as it always has: the edit
starts from the embedded default and the file materializes atomically
on the first save.

The panel is reachable from both styles, so the switch is never one-way:
the classic bar opens it from the clock popout's gear, and the framed
desktop carries its own **settings gear** on the rail, right above the
power button (on by default, `[desktop.rail] settings`; it yields
before the status pill on short screens). Switching while the panel is
open closes it cleanly — the desktop side's sheet unmaps and the bar
side's canvas shrinks — and the gear reopens it from the other style.
The desktop sheet reopens every time, and above the windows: a closed
sheet re-arms the compositor's configure handshake with a fresh unmap
commit that carries the sheet's complete creation state — the layer
included — before the resize, so neither the first live-test failure
(the gear opening only once) nor the panel sliding under application
windows after a close→reopen can recur on either niri or sway.

Beyond the four core colors, a theme may declare a contrast trio; each
absent member derives from that theme's own resolved colors, so even a
four-token custom theme gets its own chip, dim-ink and on-accent colors
— never another theme's defaults:

- `card` — raised chip surfaces (popup power buttons, media transport
  chips). Default: `hover`.
- `muted` — secondary ink: calendar weekday initials, notification
  timestamps and detail lines, the OSD's dim meter/label. Default: a
  readable 2/3 `fg` + 1/3 `bg` blend — never the hover fill, which would
  vanish on light surfaces.
- `on_accent` — content drawn on an accent fill (switch knobs in the on
  position). Default: `fg`.

The popout's reboot and power glyphs keep their Tokyo palette colors on
dark surfaces (legible there) and mix toward the theme's ink on light
ones. Each ladder rung is verified against the 3:1 graphics floor, and
the glyph falls back to opaque black/white if the theme's ink itself
cannot read on its own surface.

The panel draws real pointer feedback too: the hovered swatch gets a
thin ring, the selected preset an accent one — pending edits show
immediately and roll back to the running theme if the write fails.

### Audio indicators

The `audio` module adds two always-visible chips to its island — speaker
and microphone — with live state: sound waves on the speaker track the
volume (none at 0%, one below half, two at half or more), a diagonal
slash marks a muted device, and an unavailable device (PipeWire down, or
`wpctl` missing) draws dimmed instead of hiding — a missing `pactl`
alone only costs the device names, the chips stay lit. Updates are
event-driven: a single long-lived `pactl subscribe` child is the only
source (no polling), and the backend exists exactly while a slot
actually composes the module — the embedded default includes it, so new
bars show the chips with no setup, while bars with a custom module list
opt in without their layout changing:

```toml
[module.audio]
type = "audio"

[[slot]]
modules = ["notifications", "audio", "tray"]
```

If the event stream dies, the chips keep the last state — revival is
on-demand, never a retry loop. Both chips — and the media island — open
one shared Control Center panel on their bar (it replaces the
notification center, the popout or the settings panel there): a volume
slider for the default output and mute switches for output and
microphone, with the media card — cover art and transport controls —
below them. The
panel works even with no audio stack at all: the volume and mute rows
draw disabled while the media card keeps working over MPRIS alone.

| Action | Result |
|--------|--------|
| Click either chip, or the media island | Opens the panel (one refresh; revival of a lost stream happens here, never by polling) |
| Volume slider | Follows the pointer live; commits exactly **one** command when the drag ends — unless a snapshot made the output unavailable mid-drag, in which case the pending value is cancelled (never a retry) |
| **Silenciar salida / micrófono** | Toggles mute for that device |
| Unavailable device | Controls draw disabled and consume the press; never a retry |
| Write failure | A transient status line in the panel; the next snapshot clears it |
| Media card: **⏮ ▶ ⏭** | Previous / play-pause / next for the displayed player; a control the player does not advertise (`Can*` flags) draws dimmed and ignores presses |
| Media card while paused | Shows the paused track; play-pause resumes it |
| Nothing playing | The card shows a dimmed «Sin reproducción activa» line — no invented state |
| Failed transport command | The card's status line shows why; the next player state event clears it |

The card always commands the exact player it displays: identity and bus
owner travel with the click, and a player that was replaced in the
meantime rejects the command instead of the replacement silently
obeying a click meant for its predecessor.

#### Cover art & privacy

Cover art loads only while the panel is open — one request per distinct
source, superseded on track change and cancelled on close; nothing
loads for a closed panel, and a failed or missing cover falls back to a
dimmed note placeholder. Sources follow a strict default policy with no
configuration surface:

| Rule | Behavior |
|--------|----------|
| Allowed sources | Local files (`file://`) and HTTPS — nothing else |
| Plain HTTP and other schemes | Rejected before any network traffic |
| Private/special address ranges | Blocked — loopback, LAN, link-local, and every embedded-IPv4 family, so a "cover" URL can never probe your network (DNS rebinding is screened at every hop) |
| Redirects | Each hop re-classified and re-screened; a redirect can never downgrade to HTTP, carry credentials, or exceed three hops |
| Bounds | 4 MiB transfer, 4096 px / 4 M pixels decoded, 10 s total — enforced before decode, from the image header |
| System store / proxies | Not used — a bundled CA set, no ambient proxy or cookies |

Opening the panel forces one `wpctl` refresh (the single on-demand data
load; closing releases the panel's surface back to the bar). While the
event stream is lost, the microphone reads **desconocido** — chips dim
and drop the mute slash, the panel shows a neutral switch — because a
stale "muted" could falsely promise privacy; the next snapshot restores
current truth. If the panel's event feed thread cannot spawn, the
indicators degrade to explicit unavailable states instead of taking the
bar down.

### Battery and power profile (laptop indicators)

The framed desktop's status pill grows two more live indicators when the
machine has them (F18): a **battery** icon and a **power profile** icon,
drawn under the speaker and microphone. Both ride the same pill as the
audio chips and follow the same honesty rules:

- **Battery** reads UPower's aggregate DisplayDevice over the system
  bus (D-Bus signals, never polling): the icon's fill tracks the
  percentage and a bolt marks charging. Hovering or clicking either
  power slot opens the shared power panel — the battery line
  (`Battery · 76% · charging`) over the profile rows. No battery (a
  desktop, or UPower absent) simply draws no icon.
- **Power profile** talks to `power-profiles-daemon` — the newer
  `org.freedesktop.UPower.PowerProfiles` name when the daemon offers
  it, the classic `net.hadess.PowerProfiles` otherwise. The icon shows
  the active profile's mark (bolt / level bars / leaf); a click on a
  profile row in the panel switches it through the daemon, and changes
  made outside the shell (or by the daemon itself) repaint the pill
  and the panel through the same signals — the shell never paints
  optimistic state. Service absent → no icon.

Both watchers follow the tray's design: one blocking D-Bus thread each,
typed events into the shell's existing event loop, bounded reconnect
backoff, zero idle CPU. Profile switches run on a separate worker
thread with its own lazily-opened system-bus connection; all D-Bus work
stays off the UI thread.

The watchers also **D-Bus-activate** their daemons once per session
(`org.freedesktop.DBus.StartServiceByName`, with a method deadline,
off the UI thread): a daemon that is installed but not yet running —
the laptop's case after an upgrade — is asked to start, so the icons
appear instead of staying hidden. A missing, masked, or wedged daemon
stays a silent absence (no icon); there is no retry loop. BlueZ's
watcher does the same for `org.bluez` (safe on adapterless machines:
bluetoothd runs fine without a radio); NetworkManager is left alone.

The packages are optional (`packaging/arch/PKGBUILD` optdepends):
install `upower` for the battery indicator and `power-profiles-daemon`
for the profile icon and switching. Without them the pill just keeps
its speaker and microphone.

### Wi-Fi (NetworkManager)

A third live indicator rides the same pill when the machine has Wi-Fi
(F18): a **Wi-Fi** icon drawn from NetworkManager over the system bus
(D-Bus signals, never polling — no NM or no Wi-Fi adapter means no
icon at all). Hovering or clicking the slot opens the Wi-Fi panel:

- **On/off**: the switch row toggles NM's `WirelessEnabled`; the pill
  and the rows follow the daemon's own echo, never optimistic state.
- **Networks**: every visible network deduplicated by SSID (a
  repeater's many APs collapse into the strongest one) with signal
  bars, a security mark and the connected check. Enterprise 802.1X
  (and WEP) networks are shown dimmed as *not connectable* — the shell
  does not handle those credentials.- **Connect**: a connected row disconnects; a saved network activates
  its existing profile; an open network connects directly; a secured
  NEW network opens a password field — dots only, the password never
  renders or logs and travels solely inside the D-Bus message body to
  NetworkManager (which stores it). While the field is open the panel
  pins itself, the keyboard stays on it even if the pointer leaves,
  and Escape closes it and hands the keyboard back.
- **Feedback**: a wrong password shows *Wrong password* in the panel,
  and the half-created profile is deleted again — a broken saved
  network is never left behind.

Like the battery and power profile, Wi-Fi runs on its own blocking
D-Bus watcher thread with the tray's reconnect backoff, plus a write
worker for toggles and connections. The optional package is
`networkmanager` (already present on most systems); without it the
pill simply draws no Wi-Fi icon.

### Bluetooth (BlueZ)

A fourth live indicator rides the same pill when the machine has
Bluetooth (F18): a **Bluetooth** rune drawn from BlueZ over the system
bus (D-Bus signals, never polling — no bluetoothd or no adapter means
no icon at all; an installed-but-inactive bluetoothd is D-Bus-activated
once per session). Hovering or clicking the slot opens the Bluetooth
panel:

- **On/off**: the switch row toggles the adapter's `Powered`; the pill
  and the rows follow BlueZ's own echo, never optimistic state.
- **Devices**: paired and visible devices, each row naming its own
  action — *connected* disconnects, *paired* connects, *tap to pair*
  pairs. Rows are identified by object path and MAC address, never by
  the (collidable) display name.
- **Pairing**: the shell registers a `NoInputNoOutput` agent (and
  requests the default slot, so incoming pairings route to it).
  "Just Works" devices pair directly; a device that needs a PIN or a
  passkey reports the pairing as *not supported from the shell* — the
  agent rejects every request-shaped call, so nothing is ever
  auto-accepted, and the shell never removes a pairing on a timeout
  or an unconfirmed failure.
- **Scanning**: discovery runs ONLY while the panel is open — it
  starts when the box opens and stops the moment it closes; new
  devices arrive through BlueZ's own signals.

Like Wi-Fi, Bluetooth runs on its own blocking D-Bus watcher thread
with the tray's reconnect backoff, plus a write worker for toggles,
scans, connections and pairing. The optional package is `bluez`
(already present on most systems); without it — or without an adapter
— the pill simply draws no Bluetooth icon.

### The same indicators in the classic bar

The classic (horizontal) bar shows the same four indicators — Wi-Fi,
Bluetooth, battery and power profile — inside its audio island, right
after the speaker and microphone, drawn by the same code as the framed
desktop's status pill and under its exact gates: a machine without a
battery, profile daemon, NetworkManager or Bluetooth adapter keeps the
two-icon bar it always had, and a laptop gains the icons automatically.
This needs **no config edit**: the icons are the `audio` module's own
content, so an existing `config.toml` keeps its module order untouched.

Clicking an icon opens the classic bar's status panel — the same panel
pages the desktop's popouts draw, hosted on the audio panel's proven
mechanism (one open panel at a time, the bar surface grows, clicking
outside closes, Escape closes the Wi-Fi entry):

- **Wi-Fi / Bluetooth**: the same radio switch, network and device rows,
  and the same actions as the desktop panels — including the password
  field (dots only, keyboard pinned to the panel, Escape hands the
  keyboard back) and discovery that runs only while the Bluetooth
  panel is open.
- **Battery / power profile**: one shared power page — the battery line
  over the profile rows; a profile row click switches the profile.

The panel's box always follows its content: opening the password field,
switching panels, or new network/device rows re-measure it, so nothing
clips. Everything stays signal-driven — the panel only re-measures when
a D-Bus event actually changes the page, and idle CPU stays ~0.

### Media island

The `media` module adds an island with the song and artist of whatever is
actively playing, discovered over MPRIS (D-Bus) — Spotify, Firefox,
mpv, and any compatible player. It exists **only while something plays**:
when playback stops, the island disappears completely and the bar looks
exactly like it did before — no reserved space, ever. Paused players are
tracked internally for the Control Center's media card, which shows the
paused track with its controls.

Updates are event-driven — one blocking D-Bus subscription, no polling —
and the backend exists exactly while a slot composes the module: the
embedded default includes it, so new bars show the song with no setup,
while bars with a custom module list opt in without their layout
changing:

```toml
[module.media]
type = "media"

[[slot]]
modules = ["media"]
```

| Fact | Behavior |
|--------|----------|
| Text | «Title · Artist, Artist» — whichever the player provides; a player with no metadata falls back to its name |
| Long titles | Truncated at 40 characters with an ellipsis, same bound as window titles — and fitted to the actual island width: a bar too narrow for the track omits the island entirely, every other island keeps its exact layout |
| Several players playing | Deterministic: the island picks one and stays with it until playback or players change |
| Nothing playing | Island hidden — zero width, identical layout to a config without the module |
| Bus dies mid-playback | The island clears immediately (a stale song must not keep "playing"); it returns when the backend reconnects and re-proves playback |
| Multiple monitors | Same island on every bar (global state, like the clock) |
| Live reload | Adding/removing `[module.media]` spawns/stops the backend in place — no restart |
| Click | Opens the same Control Center panel as the audio chips — media card, volume and mutes in one place |

The island itself stays read-only; transport controls live in the
Control Center panel (see the audio section above, including the cover
art privacy rules). The feature's offline resource evidence and spec
validation live in `docs/f11-benchmark.md`.

### Notification center

The bell chip opens a history panel on its bar (replacing the popout or
settings panel there) and badges the unseen count (`9+` past nine). Add the
module and put it in a slot like any other:

```toml
[module.notifications]
type = "notifications"

[[slot]]
modules = ["notifications", "tray"]

[notifications]
enabled = true          # the daemon must run for history to fill
```

| Action | Result |
|--------|--------|
| Click the bell | Opens the center (unseen count resets); click outside closes it |
| Click a row | Dismisses that entry |
| **Limpiar todo** | Clears the whole history (footer appears when there is something to clear) |
| **No molestar** switch | Toggles do-not-disturb |
| Click the banner | Dismisses the banner (unchanged) |

Do-not-disturb gates only the banners: critical urgency still shows (the
mako/dunst convention) and every notification keeps landing in the history.
The center lists the newest six entries; the history keeps the last 50,
newest first, each with app name, summary, a body snippet and a relative
time (`ahora`, `hace 2 min`, `hace 1 h`, `hace 1 d`).

### Toast popups (framed desktop)

With the framed desktop selected, incoming notifications no longer need an
external popup daemon: the shell shows them itself as toast cards attached
to the frame's top-right corner — the same card style as the notification
panel (icon disc or the sender's image, summary and app name, the body
wrapped to two lines). Newer cards stack on top, bounded at four; the
oldest visible card leaves when the bound is reached. Expiry follows the
urgency: critical notifications stay until dismissed, normal ones expire
after 5s (or the sender's own timeout), low ones after 3.5s. A click
anywhere on a card dismisses it, as does the sender's `CloseNotification`.
While the notifications drawer is open it owns the corner and simply covers
the toasts; they reappear when it closes.

The daemon claim is cooperative: if mako, dunst or any other daemon already
owns `org.freedesktop.Notifications`, oh-shell watches the bus and claims
the name the moment that daemon exits — no restart needed. Enablement goes
through the existing `[notifications] enabled` key (config file or settings
toggle) and applies live: the daemon spawns without a restart, and turning
it off hides the toasts at once. Decoded images are bounded to 48×48 px and
the visible stack is capped, so memory stays bounded; expiry is
push-driven, with no idle timers.

v1 limitations: history and the DND switch are in-memory only, so a restart
empties both; the center shows six rows at a time (older entries stay in the
history until dismissed); the horizontal classic bar still shows its own
banner surface and D-Bus action buttons remain out of scope.

### Behavior switches (`[behavior]`)

```toml
[behavior]
auto_hide = true               # collapse to a 4px strip on full-width windows
workspace_click_switch = true  # clicking a workspace chip switches to it
```

Click-to-switch takes the keyboard to that monitor's workspace (niri
resolves the index against the focused output, so a click on any
monitor's bar lands on that monitor's workspace; sway gets the
positional-free `workspace number N`, which lands wherever that
workspace lives). Both switches also
live in the settings panel: auto-hide is not there (edit the file),
the click switch is the **Cambio por click** toggle under
**Comportamiento**.

### Dashboard tab (`[dashboard]`)

The framed desktop's Dashboard tab (F17 T12): the weather card and the
media card's bongo cat.

```toml
[dashboard]
weather = true                  # the Open-Meteo weather card; false = the module
                                # is inert: no thread, no request, no DNS
weather_city = "Lima"           # optional; absent = the city of the system
                                # timezone (/etc/localtime, e.g.
                                # America/Lima -> "Lima"). NEVER IP geolocation.
bongo_cat = true                # the media card's bongo cat (the settings
                                # panel's «Gato bongo» toggle)
```

**Weather privacy — exactly what leaves the machine**: the city NAME
(the config value, or the timezone fallback) goes to
`geocoding-api.open-meteo.com` as a query parameter, and the
coordinates Open-Meteo itself returned go to `api.open-meteo.com` for
the current conditions. Nothing else: no IP geolocation runs, no
identifiers beyond the `User-Agent: oh-shell` header, no cookies, no
ambient proxy is read, HTTPS only, redirects never followed, and every
request is bounded (8 s per call, 64 KiB per body). The fetch runs on
its own short-lived thread, only while a Dashboard tab is visible and
the in-memory cache is older than ~30 minutes (a city change
invalidates the cache immediately), and never two at a time. Offline,
rate-limited or an unknown city all land on the same honest placeholder
(the card draws «—» and "Sin datos", and one log line per distinct
reason); the last good snapshot keeps showing until its TTL expires.

The bongo cat asset is the upstream caelestia shell's `bongocat.gif`
(GPL-3) embedded verbatim; see `assets/bongocat.LICENSE` for the
provenance and the license note.

### Desktop profile (`[desktop]`)

An optional table that configures the framed desktop: a vertical rail on
one edge, a paper frame around the screen edges, drawers that grow out
of the edges, hot edges that peek them open, and the motion timings.
The table is generic and palette-independent — colors keep coming from
`[tokens]`, so the same profile serves any theme. Omitting the table
changes nothing: the horizontal bar behaves exactly as before.

```toml
[desktop]
enabled = true
hot_edges = true            # drawers peek while the pointer rests at an edge

[desktop.rail]
width = 60                  # the vertical rail, 32–120 px
logo = "distributor-logo-symbolic"  # theme icon topping the rail; empty = hidden
dashboard = true            # calendar button above the bottom cluster
layout_code = ""            # keyboard-layout chip label; empty = hidden
show_date = false           # clock date lines; the reference hides them by default
status = true               # status pill — speaker over mic, real state only
power = true                # bottom session button, always kept on tight screens
settings = true             # settings gear above the power button (the
                            # panel's opener from the desktop); yields
                            # before the status pill on tight screens
min_workspaces = 5          # empty-workspace dots pad the pill to this many slots (0–10)

[[desktop.rail.group]]      # rail sections, top to bottom (max 8, names
name = "workspaces"         # unique); each id must name a declared module
modules = ["workspaces"]

[[desktop.rail.group]]
name = "window"             # the middle shows only the active window
modules = ["focused_app"]   # (or "Desktop" when nothing is focused)

[desktop.frame]
border = 6                  # frame around the screen edges, 0–32 px
screen_radius = 12          # wallpaper window corners, 0–64 px
drawer_radius = 25          # drawer corners + concave fillets, 0–64 px

[desktop.motion]
open_ms = 420               # drawer open transition, 0–2000 ms
close_ms = 240              # drawer close transition, 0–2000 ms
leave_ms = 220              # hover-off grace before a peek closes, 0–2000 ms

[desktop.fonts]
sans = "Rubik"              # UI faces (max 64 chars each)
mono = "Cascadia Code"      # monospaced faces, e.g. the rail clock
fallback = "Noto Sans"      # used when a configured family is missing

[desktop.launcher]
wallpapers_dir = "~/Pictures/Wallpapers"  # override the >wallpaper carousel's
                                          # folder (default ~/oh-shell/wallpapers)
```

Every knob is validated on parse and on live reload: out-of-range values,
unknown keys and rail groups naming undeclared modules are config errors,
and a rejected candidate keeps the running config (the same atomicity as
every other table). A ready-to-load preset with the Caelestia Ink palette
is shipped at `src/caelestia_ink.toml` — point `OH_SHELL_CONFIG` at it.

The rail also carries the reference bar's optional slots, each a knob
above: the **logo** icon tops the first rendered section, and the
**dashboard** button, **status** pill, **power** button and — when
configured — the **layout** chip join the last one. Nothing is invented:
the status pill is the reference's statusIcons — one pill in the
surface colour carrying the speaker over the mic, the only indicators
the shell actually tracks (network, bluetooth and battery arrive with
that state) — and the layout chip shows the configured label until real
keyboard-layout state lands. The clock block draws the reference's
calendar icon over the stacked hour and minutes, with the date lines
only when `show_date` is on. A configured `focused_app` module draws
the reference's active-window entry: the app icon above the rotated
app label — the desktop entry's human `Name=` (the launcher catalog's
own discovery), falling back to the capitalized app id — rotated to
read top to bottom (90° clockwise: the first letter at the top, the
glyphs' tops facing right, "mirando hacia la derecha" and matching the
reference image's rail), both in the accent
colour, showing exactly "Desktop" over a desktop glyph when nothing is
focused. The window title never rides the rail (F17 S10); it shows in
the hover popout instead, over the icon and the app name.
(`hide_empty` stays a
horizontal-bar knob — the rail's column never hides). The now-playing
media column only renders where a config declares the `media` module;
the shipped preset keeps it in the dashboard. On short screens the rail
compacts in a fixed order — the rotated app label shrinks, then the
media title and note go with it, then tray chips drop one by one, then
the optional slots yield (the settings gear before the status pill;
power always stays) — so content never
leaves the screen.

Status (F15 T4): the desktop now maps. With `desktop.enabled = true`, the
shell creates the T2 strips as real layer surfaces on every output — a
full-height rail on the left (reserving its width from tiled windows) and
the three paper strips pinned by margins, never double-offset by other
surfaces' exclusive zones — and retires the horizontal bar while the
profile is on. The rail paints the same real shell state the bar painted
clock, workspaces, focused app, tray — from the shared per-output model,
redrawn by the ordinary dirty sweep; config reloads, output hotplug and
removal, and resolution changes (reported by the first configure) re-plan
and repaint live. Each strip exposes its planned input area as a
surface-local Wayland input region, so the transparent shadow and corner
margins never intercept the pointer. The strips stay cheap by design
(F15 T10 rework): pools are sized to the planned strips — never a
full-screen canvas — and a clock tick damages only the clock strip
instead of repainting everything. Measured live on one session: idle
PSS **43022→17973 kB (-58%)**, stable across restarts; idle CPU **2
ticks/20 s** (was ~64); swap 0. F15 T11 holds that line while cutting
churn: scratch pixmaps and text buffers are pooled across draws, and
font loading is curated to the theme's own glyph pages — Sans CJK
faces never map (~1 MiB of resident maps gone plus 3.5 MiB of
transient startup regions; only the seal's own two Serif CJK regions,
~1.4 MB, stay). Measured: PSS stable across restarts (heap 7.18 MiB
unchanged) and idle CPU down to **1 tick/15 s**. One trade-off: user
CJK content outside the seal renders as tofu; if the seal font is
missing, the curation degrades to full CJK fallback so nothing
breaks.

The rail is interactive: a left press acts like the bar's chips.
Workspace slots focus that workspace of the rail's own output — real
workspaces by their stable id (one positional-free command per backend:
niri's id reference, sway's `workspace --no-auto-back-and-forth number N`
or quoted name — the flag keeps a click on the ACTIVE workspace from
bouncing away), a padded placeholder slot via the output-paired number
commands (under sway pad numbers are resolved against the LIVE global
numbers — the smallest free one ≥ the ordinal is created on the pad's
own output, so a pad can never jump to another monitor's workspace) — tray
icons activate their SNI item, the speaker and mic toggle mute whether
they draw as the status pill's icons or as a configured audio module's
chips (each pill icon is its own hit target, ready for the hover
popouts), and the now-playing column pauses the exact player it
rendered, never a retargeted one (the dashboard's media tab resumes).
The panel-opening slots route into their desktop drawers now:
the clock and dashboard presses open the dashboard, session and
notifications open their corners; only the layout slot waits for
compositor layout state — and the
rail's modules count like bar slots for backend startup: an audio or
media module composed only by an enabled rail still spawns its backend.
With the table omitted the horizontal
bar behaves exactly as before.

The dashboard drawer (F15 T6) draws the reference's tabbed page inside
its top-edge hole: the reference's three-tab header — Dashboard · Media ·
Performance, each tab's icon stacked above its label with the active
tab's accent underline — and the pinned card grid under it. The
**Dashboard tab was rebuilt to the user's reference image (F17 T12)**:
the **weather card** (condition glyph, big temperature, one-line
description) fed by Open-Meteo — see the `[dashboard]` section below —
with the **user card** beside it (the `~/.face` avatar in its disc, the
first-letter fallback when there is no face, and three real rows:
distro from `/etc/os-release`'s `PRETTY_NAME`, compositor from the same
environment rule the IPC backend uses — `SWAYSOCK` means sway,
`NIRI_SOCKET` means niri — and uptime from `/proc/uptime`, "up 1 hour,
23 minutes"-style), the stacked clock, the Monday-first month calendar
(today on its accent disc, adjacent-month days dimmed), the
**CPU/memory/storage vertical bars** (bottom-anchored fills with a
gear, RAM-chip and disk icon below, reading the same one-per-second
sampler the Performance dials use — the sampler now runs while either
tab shows and stops when both hide), and the media card down the right.
The **Performance tab is back (F17) and
matches the user's reference image**: three circular dials in a row —
GPU temp · CPU temp (the larger primary) · Memory — each drawing a
bottom arc (temperature or memory fraction in the accent over its
track) and a top arc (usage in ink over the pale track) with the
rounded-cap end dots and the gap between them, the big figure + caption
centered (ceil °C · trimmed-decimal GiB), and the secondary figure +
caption at the dial's right edge (usage % · storage GiB). The figures
are the machine's own: CPU load and temperature from `/proc/stat`
deltas and `/sys/class/hwmon` (upstream's sensor rules — «Package
id»/«Tdie» first, «Tctl» fallback; GPU temps averaged across the GPU
chips' «edge»/«GPU core» sensors with the «junction»/«mem» fallback),
memory from `/proc/meminfo`, root-disk usage from `statvfs`, and GPU
load averaged across every `card*`'s `gpu_busy_percent`. Sampling runs
on its own thread while — and only while — the tab is visible (a
hidden tab adds no idle CPU), the UI only reads the latest snapshot,
and anything the machine doesn't expose draws the reference's "—"
no-data dash, never an invented 0%. Real shell state drives what exists: the clock comes from
the bar's own clock strings, and the media card and media tab bind to the
exact player the bar's media panel would show — title, album, artists,
cover art, a progress ring and slider from the track's position/length,
the player chip, and a transport that **completes the rail's pause-only
rule**: a rail press only pauses, while a dashboard press resumes a
paused player (CanPlay) and pauses a playing one (CanPause), never
retargeting. The seek slider commits on release (click or drag) through
MPRIS `SetPosition` when the player advertises `CanSeek`, and the shown
position advances on the existing 500 ms tick only while the dashboard is
open. Cover art loads while the dashboard (or the audio panel) is open and
is cancelled when both close; a player that exposes no art borrows it from
an identical playback (same declared length and status) that does. What
the shell doesn't track yet degrades the way the reference itself does:
a missing avatar keeps the initial disc, a machine with no answer for a
user-card row keeps that row's no-data dash, and an offline machine's
weather card keeps its placeholder. The **Media tab's cover fills its
circle completely (F17 S11)** — any aspect ratio center-crops into the
disc behind an anti-aliased circular clip, with no ring of background
around it, on both the Media tab and the Dashboard page's small media
card. Around that disc, the tab draws the reference's radial spectrum
crown: 60 accent bars with rounded caps radiating outward, their lengths
following the sound. The audio data comes from `cava`, an **optional
runtime dependency** — when it is installed, the shell spawns it with its
own generated raw-output config (60 bars, pinned to 30 fps, autosens,
upstream's 50–10000 Hz window and noise reduction) only while a Media tab
is visible AND its displayed player is playing, kills and reaps it on
hide, pause or exit (and the kernel kills it if the shell itself dies),
and repaints the tab's own strip at most 30 times a second and only when
a new frame actually arrived — measured overhead: well under 1% of a core
for `cava` plus ~0.7–1.6 ms per repaint for the crown (see the module
comment in `src/spectrum.rs`). Without `cava` — or if it dies — the crown
draws a static bar profile (one log line, per session, says so) and the
shell never exits over it. The media card's foot carries the
**bongo cat (F17 T12)**: the upstream caelestia asset embedded verbatim
(`assets/bongocat.gif`, GPL-3 — see `assets/bongocat.LICENSE` for
provenance and the license note; oh-shell ships no GIF dependency, the
frame decoding is a strict in-tree reader in `src/gif.rs`). It decodes
lazily on the first dashboard open, animates at its native 10 fps only
while the Dashboard tab is visible AND media is playing (a paused
player freezes the current frame; no idle timers exist otherwise), and
the decoded frames drop when the drawer closes. The settings panel's
**«Gato bongo» toggle** (Comportamiento section) turns it off — the
card keeps its cinnabar name seal — and the choice persists through
`[dashboard] bongo_cat` with the file's comments intact.
Pages paint strictly inside the
planned drawer spans — a mid-animation reveal clips at the shown box — and the
click APIs (`DashLayout::hit_at`, `transport_press`) are the routed
press surface: the wiring is live (tab presses and media presses
repaint the strips), the desktop keeps the `current_tab` tab memory,
the rail's clock/dashboard button opens the drawer, and the drawer
hole stays the pinned Dashboard-tab box — per-tab drawer heights
remain the documented divergence above.

F16 closes the user's fidelity notes. **The right edge no longer opens
the session buttons** — resting the pointer there, within the OSD
panel's vertical extent centered on the screen, peeks the reference's
own OSD panel instead: two vertical filled sliders (speaker volume,
then brightness — the reference's microphone row stays off by
default), the reference token sizes verbatim (30×150 columns, 12
between, 16 of padding). The sliders are live through the shell's
existing write paths only — press/drag steers the shared volume drag
machine (paced tagged writes, the release commits the final value
wherever the pointer is), wheel steps send one `SetVolume`/brightness
percent per notch, and a control whose sink is unavailable draws
dimmed and ignores input. The panel opens on device changes too (the
reference's `show()`): it lingers `osd.hideDelay` (2 s) unless a
pointer hovers it, and leaving closes it after the usual leave grace
— in framed mode the floating pill never appears for these changes;
the horizontal bar keeps it, untouched. The session drawer keeps its
own opener: the rail's power button toggles it, and since a directly
opened drawer is modal, hovering the right edge while it shows never
replaces it — the two share the edge and their boxes never overlap
(the panel yields the instant the session's box exists). And the
hover-opened drawers dim nothing: the wallpaper scrim — the frame
band's own darkening around an open drawer — rides the session alone
(the reference dims only for its session panel), fading with the
drawer's own animation; the thin drop shadow at the frame edge stays,
like the reference's panel shadow.

**The rail's hover popouts (F16 T3)** replace the hover gap the
reference fills with `popouts/`: resting the pointer on the status
pill's speaker or mic opens the audio popout — the output devices and
input devices as radio rows (the checked row is the default device,
resolved from the model's own name), a `Volume (54%)` / `Volume
(muted)` title and the live volume slider, all through the shell's
existing audio paths (press/drag steers the shared volume drag machine,
wheel steps send one `SetVolume` per notch, and a device row switches
the default via `pactl set-default-sink|source`, resyncing through the
same backend burst). Resting on the active-window column opens its
popout — the app icon, the full window title over the app's name (the
rail shows only the name; the title lives here — F17 S10; the
reference's live screencast preview stays a gap; a rail showing
"Desktop" opens nothing). Resting on a tray item with a menu opens that
menu in place, rendered level-at-a-time like the reference TrayMenu
(a parent row expands, a Back row pops, a leaf sends the DBusMenu click
and closes the popout); resting on a tray item **without** a usable
menu — the applets that ship no DBusMenu, and the ones whose exported
menu answers an empty layout — opens a hover tip with the item's own
Title, so every tray icon answers a hover (a click on the tray icon
itself keeps activating the SNI item). This machine's Cachy-Update is
the empty-layout case: it exports `Menu=/MenuBar` (with
`ItemIsMenu=false`) whose layout is permanently empty — root
`children-display` with zero children and `AboutToShow` answering
false — so the bare menu property used to route the hover into a fetch
that could never fill a box, and the tip showed once and never again
(F17 S14). The empty answer is now remembered as the item's known-empty
menu identity: the first hover converts to the title tip at once, and
every later hover decides the tip directly instead of re-fetching.
Every popout answers every hover, not just
the first (F17 S9): the leave grace used to keep the closed box's
identity while every later re-hover only re-asserted it, so the
updater's tip showed once and never again — the re-hover now re-opens
the box (and a tray menu's tree re-fetches), from the live depth when
the pointer returns mid-close. Hover routing is traceable without a
rebuild: `OH_SHELL_TRACE_HOVER=1 oh-shell` prints one stderr line per
hover decision, popout state change and popout draw (off by default;
the flag costs nothing when off). Moving to
another popout-bearing item switches the box in place; moving onto a
click-only item — the logo and the power button included — or off both
rail and box closes it after the ordinary leave grace, so the pointer
can cross into the box. The box is attached to the rail and vertically
centred on the hovered item, clamped into the screen, growing out of
the rail with the frame's own concave joins; popouts and drawers never
overlap (a modal drawer suppresses them — opening the session or the
OSD announcement closes the popout), and idle stays at zero wakeups:
the box's animation and grace ride the drawers' own pace timer.

The logo shows the distro: the configured icon name goes first (kept
only while it resolves — the preset's `distributor-logo-symbolic` is
missing from many themes), then the distro logo from os-release `LOGO`
and `ID`, resolved through the icon theme AND the XDG unthemed
fallbacks (files installed directly in the icons root — CachyOS ships
`/usr/share/icons/cachyos.svg` — and the legacy pixmaps directories).
A resolved `-symbolic` icon is a monochrome template, so it tints with
the accent ink; anything else keeps its original colours, legible on
both papers. When nothing resolves it draws the built-in prompt glyph
— never a blank slot. The same unmap rule that parks and re-arms the
settings sheet applies to every other surface: banner, tray menu,
OSD pill, strips and the launcher all re-assert their complete
creation state on remap, so nothing slides under the windows after a
hide→show cycle. The logo toggles the bottom launcher
drawer on click; hover does nothing. The power button keeps opening the
session on click only, and the speaker/mic presses keep toggling mute.

The controls, notifications and session panels (F15 T7) restate the
reference's `control.rs` + `side.rs` the same way — pure geometry,
pixels and press APIs (`render/controls.rs`) — with the wiring live:
the strips own the spans, pointer routing presses the pages, and the
rail Status target's reservation is complete (it maps to the controls
drawer; since F16 the pill's own icons carry per-icon audio targets —
the drawer's opener, now that the right edge peeks the OSD panel
instead). The controls page draws the reference's
percentage level rows — speaker and microphone bound to the real audio
snapshot through the F10 panel's exact seams (an unavailable device
draws a bare dimmed groove with no invented value and never retries; a
stale mic keeps its slider but makes no mute claim), brightness mapped
onto the gamma rig's 20..=100 range — and the notification corner
draws the center model's cards (summary · relative time · detail) under
a header with the do-not-disturb switch and Clear all, or the
reference's own "No notifications" empty card. The session menu draws
the reference's six buttons around the name seal. Every press routes
through an existing command path: level presses send `SetVolume` only
for available devices, icon presses send `ToggleMute` through the F10
gating, the switch sends the daemon `SetDnd`, note presses dismiss by
index (the F9 center's path), and session actions map onto the popout's
power paths (niri quit, sway `exit`, systemctl suspend/reboot/poweroff)
— Lock and
Hibernate have no existing path, so they stay inert instead of inventing
one. Measured heights (`controls_panel_height`, `notes_panel_height`)
feed the drawer size re-measure the strips run on every draw: an open
drawer resizes at its next driven instant, and an audio snapshot that
moves the controls height (the mic row appearing or hiding) needs no
new event — the snapshot's own draw re-measures it.

The bottom launcher (F15 T8, typed since F16 T4) completes the drawers:
the reference's row list rises from the bottom hot edge — one row per
ranked application (name over its generic line, theme icon leading) up
to the reference's `maxShown` (7, fewer on short screens), the
fully-rounded search field pinned below, and the reference's own "No
results · Try searching for something else" state when nothing lists.
Typing happens IN the drawer, on its own layer surface: the surface is
created when the drawer opens and destroyed (not hidden) when it closes,
and it alone takes the keyboard (layer-shell exclusive interactivity —
the compositor hands it the focus on niri and sway alike, so typing
works with no extra click) and owns
the pointer and the outside-click area. The frame strips never take the
keyboard. Every close path destroys it (Escape, a launch, a pick, the
logo, another drawer, the leave grace, a config reload, an output going
away), so no grab or catcher state can outlive the page. An untouched
hover peek's input region is only the page plus the hot-edge path (it
catches no outside clicks); once engaged, the whole output is covered so
a click outside closes the launcher and is consumed. The query filters and ranks through the F12 catalog's own search
— the exact match the `oh-launcher` overlay uses. Editing covers
printable text (non-ASCII and any keyboard layout — the compositor
derives the utf8), Backspace, `Ctrl+Backspace` (word), `Ctrl+U` (clear)
and held-key repeat (the overlay's policy: text, Backspace and selection
repeat; Escape and Enter never fire twice). The selection answers
`↑`/`↓`, `Ctrl+J/K/N/P`, `Tab`/`Shift+Tab` and hover; Enter launches the
selected row, a click launches its row, and the highlighted row stays in
view while the list scrolls. An untouched hover peek still closes when
the pointer leaves; once you have typed it stays open — Escape,
launching, a click outside or toggling the logo dismiss it — and the
query clears on close. Presses route through existing paths only: an
entry row launches its desktop entry through oh-launcher's `gio launch`
seam and dismisses the drawer. The drawer's depth follows its content
(the reference's own depth-at-rows rule), presses fail closed (a row the
catalog no longer lists stays inert), and unresolved icons stay blank
instead of inventing a glyph. The launcher opens from the bottom hot
edge or the rail logo. Typing `>` opens the reference's action list with
only the actions that really work here: **Wallpaper**, which
autocompletes to `>wallpaper `. That carousel shows the images in the
wallpapers folder (`[desktop.launcher] wallpapers_dir`) filtered by
file name, the current item centred and larger with its file name,
thumbnails decoded off the event loop and bounded in size and count.
The folder defaults to `~/oh-shell/wallpapers` (S26) — the folder
`oh-shell-setup` creates at install time, so your images live in the
shell's own place instead of inside `~/Pictures`; copy JPEG or PNG
files into it (e.g. extract an archive straight there:
`tar -xf mis-wallpapers.tar -C ~/oh-shell/wallpapers`) and the next
`>wallpaper` shows them, no restart needed. An existing setup keeps
working untouched: only while the new folder holds no image does the
shell fall back to the old default `~/Pictures/Wallpapers`, and an
explicitly configured `wallpapers_dir` always wins exactly as set,
empty or not. The carousel moves only with the
keyboard's arrows and the mouse wheel (F17 S15): `←`/`→`/`↑`/`↓` and
one wheel notch step one image (a touchpad's pixel stream accumulates
into the same one-step-per-120px budget, so a glide cannot run away);
Tab and hovering decide nothing here, Enter or a click picks, Escape
closes, and typing still filters. An empty folder paints the
reference's own "No wallpapers found" state plus a clear instruction —
"Copy JPEG or PNG images into:" over the exact folder path, on its own
line and never clipped (a long configured path wraps inside the band
and a cut always shows as an ellipsis). The search field below the band
is the reference's SearchBar: the
typed command stays visible and the `×` at its right clears the whole
query back to the app list (a click there never picks or dismisses).
Thumbnails decode the folder's own sizes: the local decode bounds
(64 MiB, 12000 px per side, 64 MP) cover 4K/8K/10K-class wallpapers the
network cover caps would reject, so big photos render instead of
showing the placeholder card (a decode bounds to the 768 px thumb box
before anything is retained; the transient decode buffer lives on the
worker thread only). Undecodable files show a placeholder that repaints
the moment its decode lands, the whole visible path decodes (the
outermost shown slots included), and closing the drawer releases the
thumbnails. The scan lists JPEG and PNG files only — other formats
(WebP included) stay unlisted rather than promising a decode the shell
cannot do. The real-folder render diagnostic runs read-only with
`cargo test -- --ignored --test-threads=1 real_wallpaper_corpus` —
it decodes every listed file and offscreen-renders each slot (mean-
color correspondence per slot), failing on any decode or wrong-slot
render; it soft-skips on a machine without the folder. Two more
read-only diagnostics cover the pick itself: `wallpaper_pick_latency`
(reports the pick's per-phase timings and the before/after carousel-
burst latency with a fake swaybg and the real matugen) and
`wallpaper_themes_over_real_images_keep_contrast` (derives every real
image's palette and asserts the WCAG ≥ 4.5:1 contract, printing three
representative palettes and the worst pair over the corpus). The
reference's calculator and clipboard rows stay overlay-only: the shell
has no clipboard history or math evaluator to back them.

Picking a wallpaper pins it (the chosen "Fijar el elegido" behaviour):
oh-shell proves the image decodes and that `swaybg` is executable, starts
the replacement and confirms it survives, and only then stops your
`wallpapers-rotate.service` if it is active (never disabled, never
edited) and replaces the swaybg processes it started itself. The drawn
wallpaper is never sacrificed for a failed one: the replacement is
re-checked after the stop and immediately before the old process is
replaced, a failure there restarts the rotation and keeps the previous
image, a crash-on-start leaves both untouched, and nothing is persisted
until the draw succeeded. Each swaybg child exits with oh-shell
(`PR_SET_PDEATHSIG`), so restarts never accumulate orphans; the startup
pin re-applies the saved image from the same serialized worker as user
picks. The pick is remembered atomically under
`$XDG_STATE_HOME/oh-shell/wallpaper` (raw path bytes), and a theme is
derived from the image with `matugen`, written through the same atomic,
evaluated, comment-preserving `[tokens]` writer the settings theme
gallery uses. The scheme follows the image: the pick's one bounded
decode also measures its mean luminance, a dark image derives the dark
scheme and a light one the light scheme, and the paper is a visibly
tinted family from the image (dark surface container, light primary
container) — never a near-white that reads as "nothing changed". The
mapping is then contrast-enforced in code: every text/icon ink on its
own surface (paper, cards, hover, pill, selected chips, accent fills)
is nudged until every pair holds WCAG ≥ 4.5:1, ink side only, so the
image's colour stays in the background while everything drawn on it
stays readable. A pick never queues behind thumbnail decodes: picks and
pins jump ahead of queued previews on the wallpaper worker, the pick's
own pre-draw decode is the single bounded thumbnail decode (reduced
JPEG path), and the theme derivation runs after the draw, so a pick
applies well under a second on a typical image (measured headlessly:
~0.25 s over a carousel burst that cost ~0.67 s queued, with worst-case
corpus decode 140 ms and matugen ≤ 1 s; the wallpaper itself appears
before matugen runs). A manual theme change made while matugen runs wins
over the late palette, even when that palette's event is already queued;
the config watcher follows a symlinked config to the file the writer
actually replaces, so the derived theme still applies there. Missing
`swaybg`, `systemctl` or `matugen` degrades with a log line: the
wallpaper applies without the theme, and
the rotation service is never stopped when the image cannot be drawn.
All wallpaper paths are absolute before they reach a process argument,
so a folder starting with `-` is never read as an option. To unpin and
let the rotation own the wallpaper again:

```sh
rm "${XDG_STATE_HOME:-$HOME/.local/state}/oh-shell/wallpaper"
systemctl --user start wallpapers-rotate.service
```

### What the chips show

- **workspaces** — one chip per workspace; the focused one accented, a
  red dot (`[tokens] urgent`) marks a workspace with a window asking
  for attention.
- **focused_app** — the focused app's icon (icon-only by default); the
  page title shows always when `[module.focused_app] show_title = true`
  — also the **Título de la página** toggle in the settings panel.
- **clock** — `HH:mm · day mon` + a mini month calendar in the popout
  (today accented).

## App launcher (`oh-launcher`)

A standalone overlay binary: one keybind opens a centered 480×480 search
field over your apps, relevance-ranked (name, id, generic name, keywords —
a blank query lists everything alphabetically). Inside the F15 framed
desktop the bottom launcher drawer types directly into its own field —
the same catalog and ranking, with the keyboard riding the drawer — and
this overlay remains the standalone surface (its entry rows launch
through the same seam below). The process **exists only
while open** — Escape, a successful launch, keyboard-focus loss or the
compositor closing the layer all end it; there is no daemon. The bar
(`oh-shell`) is untouched; `default-run` keeps bare `cargo run` on the bar.

```bash
cargo build --release --bin oh-launcher
./target/release/oh-launcher
```

| Key | Action |
|-----|--------|
| type | search — every whitespace token must match, ranked exact word > prefix > substring > fuzzy |
| `↑` / `↓` | move the selection (clamped at both ends) |
| `Enter` | launch the selected entry |
| `Esc` | close |

Launching is delegated to **GIO**: the selected entry's absolute `.desktop`
path is handed to `gio launch` — oh-launcher never runs `Exec=` itself, so
`DBusActivatable`, `Terminal=` and workdir semantics all follow the desktop
spec. The only requirement is `gio` on `PATH` (present on any desktop
distro); without it the view shows a banner and stays open. Discovered
apps follow the XDG spec (`XDG_DATA_HOME` + `XDG_DATA_DIRS`,
`OnlyShowIn`/`NotShowIn` honored) — nothing is installed or indexed ahead
of time.

### Compositor keybindings (oh-launcher)

```kdl
// ~/.config/niri/config.kdl
binds {
    Mod+D { spawn "oh-launcher"; }
}
```

```ini
# ~/.config/sway/config
bindsym $mod+d exec oh-launcher
```

The compositor spawns the binary per activation; the overlay maps
centered on the layer and the process is gone again on Escape or launch.

Resource evidence (open-memory RSS/PSS measured on a virtual KWin session,
isolated end-to-end runs, suite time) lives in `docs/f12-benchmark.md`.

## OSD indicators

One floating pill (168×44, bottom center) that flashes what just changed:
speaker, microphone or a sun for the shell's software brightness, each with
a meter and the exact percent. It is **passive** — no keyboard focus, an
empty pointer input region (clicks pass through) — and hides itself ~1.5 s
after the last change (the deadline is checked on a shared 500 ms timer, so
it lands within 2 s); there is no config to set up. Its surface is only
ever committed with a real size: a pill that was never shown (framed mode,
where the OSD panel replaces it) commits nothing on expiry, never a
zero-sized request against its bottom-only anchor.

Volume and mic react to **any** source — media keys, external apps or the
shell's own sliders all move the same audio state the backend watches, so
the pill follows without new shortcuts; brightness follows only the clock
popout's "Brillo" slider, which applies through `gammastep` as before.
Startup is silent (the first reading of each device is a baseline, never a
pop), duplicate snapshots don't extend the window, and audio devices going
away or coming back re-baseline silently instead of flashing a bogus 0%
pill. Volume and mic need the `audio` module (the embedded default
includes it). The pill paints with the active theme; a live reload applies
new colors on the next paint — while hidden, nothing appears until the
next change. One caveat: the pill rides the first bar's output, and if
that display disappears the overlay is dropped — shows become no-ops
until the shell restarts.

With the framed desktop (`[desktop]`) on, device changes surface through
the right-edge OSD panel instead (F16 S7) — the reference's own panel:
two vertical filled sliders, speaker volume and brightness (the
reference's microphone row stays off by default), peeking from the right
edge and reachable three ways: resting the pointer on the right edge
within the panel's vertical extent, a device change anywhere (opens on
change, lingers 2 s, hides unless hovered — the reference's
`osd.hideDelay`), and drag/wheel on the sliders themselves. The sliders
write through the exact paths the rest of the shell writes through — the
shared volume drag machine (paced tagged writes, release commits the
final value), `store_brightness` for the gamma rig — and an unavailable
sink draws its column dimmed and ignores input. In this mode the
floating pill stays hidden (the panel replaces it for these changes);
the horizontal-bar profile keeps the pill exactly as above.

Isolated end-to-end verification (virtual KWin, private session, protocol-
level lifecycle evidence and timings) lives in `docs/f13-benchmark.md`.
