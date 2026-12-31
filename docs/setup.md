# What oh-shell-setup does

The per-user setup reference, moved verbatim from `README.md`.

Run per user, no root (idempotent — a second run changes nothing):

```sh
oh-shell-setup          # apply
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
