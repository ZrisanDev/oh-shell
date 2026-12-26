# F3 Benchmark — live-reload + DBusMenu footprint

Measured on F3 (commits 9598865..de17d29): the full bar — the F2 stack
(config-driven islands, live SNI tray, notifications gated off) plus the
F3 additions: inotify config watcher **active** on the `OH_SHELL_CONFIG`
file, reload debounce machinery armed, DBusMenu client compiled in
(idle — the menu DBus connection is lazy, created only while a menu is
open). The bar now runs from `~/.config/oh-shell/config.toml` (copy of
the embedded default). Same methodology as F0–F2:
`scripts/benchmark.sh <pid> 8`, /proc sampling, niri 26.04, DP-2,
release build.

## Results

| Process | Build | RSS | Peak | CPU idle |
| --- | --- | --- | --- | --- |
| **oh-shell F3** (bar + tray + watcher + menu client idle) | release | **16.0 MB** | 16.0 MB | 0.00% |
| oh-shell F2 (bar + tray + notifications off) | release | 16.1 MB | 16.1 MB | 0.00% |
| oh-shell F1 (bar, config-driven, no tray) | release | 13.0 MB | — | 0.12% |
| crabshell 1.4 (same scope: bar + tray + notifications) | release | 25.3 MB | — | 0.00% |
| quickshell (user config, reference) | — | 231 MB | — | — |

## Identity target (S5)

Target: ≤17 MB total idle. **Met: 16.0 MB** (1.0 MB headroom). The whole
F3 delta is noise-level — an inotify fd, one debounce timer, and
compiled-in menu code with no live connection until a menu opens (an
open menu adds one transient DBus connection + the popup surface; not
measured, transient by design). Still 1.6× under crabshell at
comparable scope, 14× under Quickshell.

## F3 live verification (this session)

- **S6a reload works**: edited `accent = "#7aa2f7"` → `"#bb9af7"` in
  `~/.config/oh-shell/config.toml`; grim frames before/after differ
  (md5); the bar redrew instantly, same pid, no restart.
- **S6b bad config survives**: appended garbage to the TOML; log shows
  `invalid TOML: key with no value, expected `=` (line 72); keeping the
  running config`; process survived, frames kept rendering at normal
  size (no blank bar). Restored afterwards.
- **S4 native table**: the file config carries
  `[notifications] enabled = false` and parses end to end with no
  theme.rs split hack.
- **S6c tray menu**: right-click → menu → click is the user's live test
  (no Wayland input injection available to the agent).

## Known debt (logged, not benchmark-relevant)

- A stale `MenuEvent::Updated` from a previous menu session can in
  theory refresh a newer menu's tree (events carry no session id;
  generation guards bound respawns, not in-flight events).
- Reload changes to `[notifications] enabled` don't start/stop the
  running daemon — the gate is startup-only.
- Menu row height assumes the default text size.

## Reproduce

`cargo build --release`,
`OH_SHELL_CONFIG=$HOME/.config/oh-shell/config.toml OH_SHELL_OUTPUT=DP-2
./target/release/oh-shell &`,
`scripts/benchmark.sh "$(pgrep -x oh-shell)" 8`.
