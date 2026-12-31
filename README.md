# oh-shell

A small, fast desktop shell for **Wayland**, written in **Rust**. It gives
you a status **bar** or a full **framed desktop** (Caelestia-style: a left
rail, drawers, a wallpaper window), an **app launcher**, live **status
icons** (Wi-Fi, Bluetooth, battery, power profile), **notifications**,
**media** controls, wallpaper picking with automatic theming — and a
**settings panel** with live reload, so most tweaks never touch a text
editor. It runs under **sway** and **niri**.

It is measured per feature: the whole desktop sits around **~16 MB of RAM
at idle** (one bar: 15.9 MB, two bars: 16.4 MB, 0.00% CPU) and the launcher
exists only while it is open (14.5 MB RSS / 7.3 MB PSS). Evidence:
[docs/f6-benchmark.md](docs/f6-benchmark.md) and
[docs/f12-benchmark.md](docs/f12-benchmark.md).

Two looks, one config file:

- **Classic bar** — a thin horizontal strip of islands (workspaces, focused
  app, media, clock, notifications, audio, tray), one bar per monitor.
- **Framed Caelestia desktop** — a vertical rail on the left, a paper frame
  around the screen, drawers that grow out of the edges, a dashboard with
  weather and media cards. This is the default after install.

License: GPL-3.0-or-later (see [License](#license-and-attribution)).

## Requirements

- An **Arch-based** GNU/Linux system with **pacman**, on **x86_64** (the
  release packages are built for that architecture; oh-shell is developed
  on CachyOS with sway).
- A **Wayland session running sway or niri**. sway users get everything
  wired by the setup tool (below); niri users run the shell from their own
  config and never need sway. Without compositor IPC the bar still runs —
  it logs one line and simply shows no workspace data.
- **A real terminal for the install**: the installer asks for your **sudo
  password** and pacman asks for **confirmation** — both read the terminal,
  never the pipe.
- Run it as **your desktop user**, never as root (both the installer and
  the setup tool refuse root).

Installed automatically as package dependencies (verified real package
names): `sway`, `swaybg`, `matugen`, `playerctl`, `cava`, `grim`, `slurp`,
`brightnessctl`, `libpulse` (provides `pactl`), `wireplumber` (provides
`wpctl`), `noto-fonts`, `ttf-cascadia-code`, `freetype2`, `libxkbcommon`,
`bash`. The shell degrades cleanly if an optional piece is missing (see
[Optional services](#optional-services)).

## Install

On any Arch-based system with pacman, as your normal user, one command:

```sh
curl -fsSL https://raw.githubusercontent.com/ZrisanDev/oh-shell/main/install.sh | sh
```

Piping runs whatever `main` serves, so prefer looking at
[install.sh](install.sh) first — it is short and commented; the
[manual install](#manual-install) below is the fully inspectable
alternative.

**The installer is interactive**: `sudo pacman -U` asks for your password
and pacman asks you to confirm the install; both prompts read your
terminal. Do not run it as root, and do not run it from a terminal that
cannot prompt (the installer aborts if there is no terminal for pacman's
question).

What the installer does, in order:

1. Refuses to run as root, on systems without pacman or sudo, and on
   anything that is not x86_64.
2. Downloads `oh-shell-x86_64.pkg.tar.zst` plus its `.sha256` from the
   latest GitHub release into a temp directory (removed on exit), verifies
   the checksum and aborts on a mismatch.
3. Installs the package with `sudo pacman -U` (interactive, see above).
4. Runs `oh-shell-setup` as your user — writes your default config, the
   wallpapers folder and the sway wiring (see
   [What oh-shell-setup does](docs/setup.md#what-oh-shell-setup-does)).
5. If your `~/oh-shell/wallpapers` folder still holds no image, downloads
   the wallpaper pack (`wallpapers-laptop.tar`, a flat tar of JPGs,
   ~20 MB) plus its `.sha256` from the
   [`wallpapers-v1` release](https://github.com/ZrisanDev/oh-shell/releases/tag/wallpapers-v1),
   verifies the checksum, refuses any archive member whose path would
   escape the folder, and extracts it there **without ever overwriting an
   existing file**. Images already in the folder always win; the images in
   the pack **belong to their authors**. This step is best-effort: any
   problem only warns and the install continues. If `oh-shell-setup`
   itself fails (say, the sway validation aborts on an existing install),
   the wallpaper step still runs and the setup's exit status is raised at
   the end, unchanged.

Environment overrides:

| Variable | Effect |
|----------|--------|
| `OH_SHELL_VERSION=0.1.0` | install tag `v0.1.0` instead of the latest release |
| `OH_SHELL_NO_SETUP=1` | skip the `oh-shell-setup` step (run it later yourself) |
| `OH_SHELL_NO_WALLPAPERS=1` | skip the wallpaper pack download and extraction |

### Manual install

Download both assets from the
[latest release](https://github.com/ZrisanDev/oh-shell/releases/latest)
and install by hand:

```sh
sha256sum -c oh-shell-x86_64.pkg.tar.zst.sha256   # must print ... OK
sudo pacman -U oh-shell-x86_64.pkg.tar.zst
oh-shell-setup
```

## First steps

Log into sway (the setup wired `exec oh-shell` into your sway config, so
the shell starts by itself) — or start `oh-shell` from your niri config.
You land on the **framed Caelestia desktop**: a left rail (logo,
workspaces, active window, tray, clock, status pill, settings gear, power
button) and a paper frame around the screen. Don't like it? Open the
settings panel (next section) and switch **Estilo: Escritorio Caelestia**
off to get the classic horizontal bar instead. The switch is live and
persists in your config.

### Keyboard shortcuts (sway)

These come from the managed include `~/.config/oh-shell/sway.conf`; every
binding carries sway's `--no-warn` flag, so a key your config already
bound is taken over silently (`oh-shell-setup --revert` undoes it):

| Keys | Action |
|------|--------|
| `$mod+d` | open the app launcher (`oh-launcher`) |
| `XF86AudioPlay/Pause/Next/Prev/Stop` | media keys via `playerctl` (the shell follows the state for its OSD) |
| `XF86AudioRaiseVolume` / `LowerVolume` / `Mute` / `MicMute` | volume ±5% and mutes via `pactl` (or `wpctl` when pactl is absent) |
| `XF86MonBrightnessUp` / `Down` | brightness ±5% via `brightnessctl` |
| `Print` | region screenshot (`grim` + `slurp`) saved into `~/Pictures/Screenshots/` |

### The app launcher

`$mod+d` opens a centered search overlay (**oh-launcher**); type to search
your installed applications, `↑`/`↓` to choose, `Enter` to launch,
`Escape` to close. The process exists only while it is open — there is no
daemon. Inside the framed desktop the same catalog powers the **bottom
launcher drawer**: hover the bottom edge (or click the rail's logo) and
type right in the drawer.

Typing `>` switches to the action list; today's action is
**`>wallpaper`** — see the next section.

### Wallpapers

Your wallpapers live in `~/oh-shell/wallpapers` — the folder the setup
creates. Copy **JPEG or PNG** files into it (other formats, WebP included,
are not supported and stay unlisted); an archive extracts straight there,
e.g. `tar -xf mis-wallpapers.tar -C ~/oh-shell/wallpapers`. While the
folder holds no image the shell falls back to the old default
`~/Pictures/Wallpapers`, and a configured
`[desktop.launcher] wallpapers_dir` always wins (see
[Desktop profile](docs/configuration.md#desktop-profile-desktop)).

Open the launcher drawer, type `>` then `wallpaper` and press `Enter`: a
carousel shows your images — `←`/`→`/`↑`/`↓` or the mouse wheel step one
image, `Enter` or a click **picks** it, `Escape` closes. Picking pins the
wallpaper and derives a matching colour theme from the image with
`matugen` (dark image → dark theme, light image → light theme), written
into your config with full contrast enforcement. To unpin and hand the
wallpaper back to a rotation service:

```sh
rm "${XDG_STATE_HOME:-$HOME/.local/state}/oh-shell/wallpaper"
systemctl --user start wallpapers-rotate.service
```

### The settings panel

Click the clock on the classic bar and hit the **gear** in the popout — or,
on the framed desktop, the **settings gear** on the rail (above the power
button). The panel edits your `config.toml` in place — your comments
survive — and every change live-reloads instantly:

- **Estilo** (Comportamiento section): switch between the framed Caelestia
  desktop and the classic bar.
- **Tema**: six built-in palettes — Tokyo Night (default), Catppuccin
  Mocha, Gruvbox Dark, Nord, Rosé Pine and Caelestia Ink.
- **Apariencia**: island rounding, chip spacing, line height, font size,
  bar height/gap, tray icon size.
- **Comportamiento**: workspace click-to-switch, «Gato bongo», notification
  daemon, «Título de la página».
- **Monitores**: enable or disable each monitor's bar, live.

### Status icons: Wi-Fi, Bluetooth, battery, power profile

The framed desktop's status pill (and the classic bar's audio island)
shows live icons for whatever your machine actually has — a desktop
without Bluetooth simply draws no Bluetooth icon:

- **Wi-Fi** (NetworkManager): signal icon; the panel lists networks,
  connects (saved, open or password-prompted — the password never renders
  or logs), toggles Wi-Fi off/on, and disconnects. Enterprise 802.1X and
  WEP networks show dimmed as not connectable.
- **Bluetooth** (BlueZ): the panel pairs "Just Works" devices, connects,
  disconnects and toggles the adapter. **Devices that need a PIN or
  passkey cannot be paired from the shell** — pair those with
  `bluetoothctl` or a GUI tool instead. Scanning runs only while the
  panel is open.
- **Battery** (UPower): fill tracks the percentage, a bolt marks charging.
- **Power profile** (power-profiles-daemon): bolt / bars / leaf; click a
  row to switch profiles.

Clicking any icon opens its panel. These indicators have had **limited
real-hardware testing** — if something misbehaves, please report it. The
optional packages are listed under
[Optional services](#optional-services).

### Notifications

oh-shell replaces mako/dunst with its own daemon: setup comments their
autostart lines (never deletes them) and enables oh-shell's. Banners
appear as toasts on the framed desktop; the bell chip opens a history
panel (last 50, newest first) with a do-not-disturb switch. History is
in-memory: restarting the shell empties it. If another notification
daemon owns the bus, oh-shell leaves it alone.

### Session actions

The rail's power button opens the session drawer: logout (niri quit /
sway exit), suspend, reboot and poweroff through `systemctl`. Lock and
Hibernate have no working path yet and stay inert.

## Update

Re-run the same install command — your `~/.config/oh-shell/config.toml`
is kept (setup never overwrites an existing config):

```sh
curl -fsSL https://raw.githubusercontent.com/ZrisanDev/oh-shell/main/install.sh | sh
```

Then **restart the session** so the new binary is the one running: under
sway, `pkill -x oh-shell; swaymsg exec oh-shell` — or simply log out and
back in (that works under niri too).

## Uninstall or revert

```sh
oh-shell-setup --revert     # restores the pre-setup sway config
                            # (see [What oh-shell-setup does](docs/setup.md))
sudo pacman -R oh-shell
```

`--revert` removes the managed files, restores your previous sway config
from backups, and drops the state record. It **never touches
`~/oh-shell/wallpapers`** — your images always survive. Every pre-revert
file stays under `~/.config/oh-shell/backups/`.

## Optional services

Everything below is optional — the shell degrades cleanly (one log line,
or an absent icon) without it:

| Package | What it adds |
|---------|--------------|
| `niri` | run the shell under the niri compositor (under sway it is **not** required) |
| `papirus-icon-theme` | fuller tray and rail icon coverage (built-in fallbacks otherwise) |
| `noto-fonts-cjk` | CJK glyph coverage (costs a little resident memory) |
| `upower` | battery percentage and charge state (absent = no battery icon) |
| `power-profiles-daemon` | power-profile icon, panel and switching (absent = no icon) |
| `networkmanager` | Wi-Fi indicator, panel and connections (absent or adapterless = no icon) |
| `bluez` | Bluetooth indicator, panel, pairing and connections (absent or adapterless = no icon) |

One preset font face, `Rubik`, is not packaged in the configured repos
(AUR only); `[desktop.fonts] fallback = "Noto Sans"` covers its absence.

> **TLP users**: `power-profiles-daemon` and TLP conflict. Do **not**
> unmask or enable the daemon to get the power-profile icon — suggest the
> `tlp-pd` route instead and ask the user how to proceed.

## Troubleshooting

- **The shell is not running** — start it from a terminal (`oh-shell`) and
  read the log. A missing or unreachable compositor IPC (`SWAYSOCK` /
  `NIRI_SOCKET`) degrades to one log line: the shell keeps running, only
  workspace data is missing.
- **The shell looks stale after an update** — you are still running the
  old binary. Restart the session (see [Update](#update)).
- **`oh-shell-setup` says validation was skipped** — `sway -C` cannot run
  in this environment (no seat/backend, e.g. SSH or another compositor's
  session). This is an environment failure, not an invalid config: the
  edits are kept.
- **`oh-shell-setup` exits 2** — sway rejected the config after the edit.
  The run rolled itself back from its backups; fix the config problem it
  printed and re-run.
- **A wallpaper does not appear in the carousel** — only JPEG and PNG are
  supported; check the folder (`~/oh-shell/wallpapers` by default) and any
  `wallpapers_dir` override.
- **Bluetooth pairing fails** — devices that need a PIN or passkey are
  not supported from the shell; use `bluetoothctl` or a GUI.
- **Wi-Fi or Bluetooth misbehaves** — these indicators have had limited
  real-hardware testing; reports are welcome. A wrong Wi-Fi password
  shows *Wrong password* in the panel and the half-created profile is
  cleaned up.
- **Where things live** — config `~/.config/oh-shell/config.toml`; managed
  sway include `~/.config/oh-shell/sway.conf`; backups
  `~/.config/oh-shell/backups/<UTC>/`; setup state
  `~/.config/oh-shell/setup-state`; wallpapers `~/oh-shell/wallpapers`
  (never removed, not even by `--revert`).
- **Measure consumption** — `oh-shell-usage 5` samples CPU and memory of
  every oh-shell process over 5 seconds.
- **Trace a problem** — `OH_SHELL_PERF_LOG=/tmp/perf.log oh-shell` logs
  one line per strip draw; `OH_SHELL_TRACE_HOVER=1 oh-shell` traces hover
  and popout decisions. Both are off by default.

Details of what setup writes and how it validates:
[What oh-shell-setup does](docs/setup.md#what-oh-shell-setup-does).

## For AI agents

> **This section is for AI assistants and agents operating on a user's
> machine. It is a precise, ordered recipe. Everything in it is verified
> against the repository sources (`install.sh`, `scripts/oh-shell-setup`,
> `packaging/arch/PKGBUILD`, `src/default_config.toml`, `src/`). Do not
> improvise beyond it.**

### What an agent must NOT do

1. **Never run as root.** The installer and `oh-shell-setup` both refuse
   UID 0. The only sudo steps in the whole flow are `pacman -U` /
   `pacman -R`, and pacman prompts the human in the terminal.
2. **Do not kill or restart the user's compositor** (no `pkill sway`, no
   `niri msg … quit`). To restart the shell itself use
   `pkill -x oh-shell` and relaunch it — and ask the user first.
3. **Do not overwrite or regenerate `~/.config/oh-shell/config.toml`.**
   It is the user's file; `oh-shell-setup` only writes it when absent, and
   you must respect the same rule. Prefer the settings panel or a small
   targeted edit.
4. **Do not delete or clean `~/oh-shell/wallpapers`** — the user's images.
   Even `oh-shell-setup --revert` keeps this folder.
5. **Do not unmask, enable or start `power-profiles-daemon` when TLP is
   active** — the two conflict. Suggest the `tlp-pd` route instead and ask
   the user how to proceed.
6. **Do not hand-edit the user's sway config** to add or remove oh-shell
   pieces. Use `oh-shell-setup` / `oh-shell-setup --revert`: it backs up,
   tags and validates.
7. **Do not pair Bluetooth devices that need a PIN or passkey from the
   shell** — that is not supported. Tell the user to use `bluetoothctl`
   or a GUI.
8. **Do not install or remove packages without the user's explicit
   confirmation**, and do not pipe `curl` straight into a root shell.

### Step 1 — check prerequisites

Run as the desktop user (not root, not via sudo):

```sh
uname -m                      # expect: x86_64
id -u                         # expect: anything but 0
command -v pacman sudo sha256sum mktemp tar   # expect: one path each
command -v curl || command -v wget            # expect: at least one path
command -v sway niri          # expect: at least one path
echo "SWAYSOCK=$SWAYSOCK NIRI_SOCKET=$NIRI_SOCKET"  # non-empty inside a live session
```

If `pacman` is missing, the machine is not Arch-based: stop and tell the
user (the installer refuses too). If neither `SWAYSOCK` nor
`NIRI_SOCKET` is set you are not inside a live Wayland session — the
shell will run but without workspace data.

### Step 2 — install (INTERACTIVE — needs the human)

The one-command install asks for the **sudo password** and a **pacman
confirmation**, and both prompts read the terminal (`/dev/tty`), never a
pipe. A non-interactive agent cannot answer them: **hand this step to the
user**, or run it in a terminal the user controls:

```sh
curl -fsSL https://raw.githubusercontent.com/ZrisanDev/oh-shell/main/install.sh | sh
```

Optional, non-interactive-friendly variants (still need pacman's prompt):

```sh
OH_SHELL_NO_WALLPAPERS=1 curl -fsSL https://raw.githubusercontent.com/ZrisanDev/oh-shell/main/install.sh | sh  # skip the ~20 MB wallpaper pack
OH_SHELL_NO_SETUP=1 curl -fsSL https://raw.githubusercontent.com/ZrisanDev/oh-shell/main/install.sh | sh      # skip per-user setup (run oh-shell-setup manually later)
```

To pin a version instead of the latest release, prefix with
`OH_SHELL_VERSION=<version>` (e.g. `OH_SHELL_VERSION=0.1.0`).

### Step 3 — verify the install succeeded

```sh
pacman -Q oh-shell                                            # expect: oh-shell <version>-<release> (e.g. oh-shell 0.1.5-1)
command -v oh-shell oh-launcher oh-shell-setup oh-shell-usage # expect: four paths under /usr/bin
test -f ~/.config/oh-shell/config.toml && echo "config ok"    # expect: config ok (unless OH_SHELL_NO_SETUP=1 was used)
ls ~/oh-shell/wallpapers | head                               # expect: images (unless NO_WALLPAPERS, or the user had images)
grep -c "include ~/.config/oh-shell/sway.conf" ~/.config/sway/config   # expect: 1 (sway only; niri is not wired)
oh-shell-setup --dry-run                                      # expect: "[dry-run] would …" lines only — writes nothing
```

Inside a live sway/niri session, verify the shell is actually running:

```sh
pgrep -x oh-shell      # expect: one PID
pgrep -x oh-launcher   # normally empty — the launcher exists only while open
```

If the user has no sway config at all, setup seeds one from
`/etc/sway/config` and appends the include; under niri nothing is wired —
the user starts the shell from their own niri config.

### Step 4 — configure (ASK before touching user files)

- The live config is `~/.config/oh-shell/config.toml` (override with the
  `OH_SHELL_CONFIG` environment variable). Saving it live-reloads the
  shell — a broken file keeps the running bar and logs the parse error.
- **Never overwrite the whole file** (rule 3 above). Prefer the settings
  panel's writer or minimal targeted edits; both keep the user's comments.
- The embedded default (Tokyo Night bar) applies when the file is absent
  or broken; nothing exits the shell.
- Optional packages (`upower`, `power-profiles-daemon`, `networkmanager`,
  `bluez`, `papirus-icon-theme`, `noto-fonts-cjk`) add indicators and
  icons — install **only with the user's confirmation**, and respect the
  TLP rule above.

### Step 5 — update

Re-run the same install command from Step 2 (it is safe to re-run; the
user's `config.toml` is kept), then **restart the session** so the new
binary runs: `pkill -x oh-shell; swaymsg exec oh-shell` under sway (ask
first), or log out and back in. Do not kill the compositor (rule 2).

### Step 6 — revert or uninstall

```sh
oh-shell-setup --dry-run    # preview first
oh-shell-setup --revert     # restores the pre-setup state; needs NO sudo
sudo pacman -R oh-shell     # interactive pacman prompt — hand to the user
```

`--revert` keeps `~/oh-shell/wallpapers` and leaves every pre-revert file
under `~/.config/oh-shell/backups/`.

### Step 7 — diagnose

```sh
oh-shell-setup --dry-run                 # what would change right now
cat ~/.config/oh-shell/setup-state       # what the last apply recorded
ls ~/.config/oh-shell/backups/           # timestamped backups of every edited file
oh-shell-usage 5                         # CPU/memory of every oh-shell process over 5 s
```

- The shell logs to stdout/stderr: run `oh-shell` from a terminal to see
  why it is unhappy. A missing compositor socket is one log line and no
  workspace data — not a crash.
- `OH_SHELL_PERF_LOG=<path> oh-shell` and `OH_SHELL_TRACE_HOVER=1
  oh-shell` are opt-in diagnostics (frame draws; hover/popout decisions).
- `oh-shell-setup` validates with `sway -C` headlessly and probes first:
  if the probe fails (no seat — SSH, CI, another compositor), validation
  is **skipped and the edits are kept**; only a real config error stops

## Documentation index

- **[Configuration reference](docs/configuration.md)** — the full TOML
  reference: modules, slots, themes, audio and status panels,
  `[behavior]`, `[dashboard]` and the `[desktop]` profile.
- **[App launcher and OSD indicators](docs/launcher-and-osd.md)** —
  `oh-launcher` keys and GIO launching, compositor keybindings, the OSD
  pill.
- **[What oh-shell-setup does](docs/setup.md)** — everything the setup
  writes, validates, backs up and reverts.
- **[Development and contributing](docs/development.md)** — build from
  this checkout, tests, `oh-shell-usage` and frame-churn diagnostics.
- **[The framed desktop in depth](docs/desktop-reference.md)** —
  implementation reference for the `[desktop]` profile.
- **[Project status and architecture](docs/status-and-architecture.md)** —
  frozen stack, compositor-IPC positioning, status chronicle.
- Per-feature benchmark evidence lives in `docs/f*-benchmark.md`.

## License and attribution

oh-shell is GPL-3.0-or-later — the `LICENSE` file at the repository root,
shipped in the package. The embedded bongo cat and the ported
design/metrics come from caelestia-dots/shell (GPL-3, commit
`e6457dec207fddd11c43681f66d0d8d982a67e10`); the attribution and
provenance ship in the package (`NOTICE`, `assets/bongocat.LICENSE`).
