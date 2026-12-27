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
nobody else measures per feature. niri-first.

**Status**: F6 complete — **auto-hide**: a bar collapses to a 4px reveal
strip while the focused window spans the full width of its monitor and
comes back on hover (opt-in: `[behavior] auto_hide = true`); every
output can enable/disable its own bar from the settings panel's
"Monitores" section (live, no restart). Plus everything from F5:
**one bar per connected output** with hotplug, per-output focused-app
islands, and the niri event stream consumed as **typed events** (one
startup snapshot, zero subprocess re-querying). F4 still stands: TOML
rendering with **live reload**, tray with SVG icons and DBusMenu
menus, opt-in notifications v1, and the settings panel from the clock
popout. Idle footprint **15.9MB one bar / 16.4MB two bars / 0.00%
CPU** (see `docs/f6-benchmark.md`; F5 in `docs/f5-benchmark.md`, F4 in
`docs/f4-benchmark.md`, earlier in `docs/` and `docs/spike/`). Next:
F7 — deep chips (urgency, window counts), per-output TOML, overview.
See `odd/tasks/f6-auto-hide.md`.

## Configuration

oh-shell reads a TOML document: the embedded Tokyo Night default, or
`OH_SHELL_CONFIG` (typically `~/.config/oh-shell/config.toml`). The file
**live-reloads**: save it and the bar redraws instantly — a broken file
keeps the running bar and logs the parse error, no restart ever.
Don't want to hand-edit? Click the clock to open the popout, then the
**gear button**: a settings panel (themes, sliders, toggles) that edits
this same file in place — your comments survive.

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
on-demand, never a retry loop. Both chips open one shared panel on their
bar (it replaces the notification center, the popout or the settings
panel there): a volume slider for the default output and mute switches
for output and microphone.

| Action | Result |
|--------|--------|
| Click either chip | Opens the panel (one refresh; revival of a lost stream happens here, never by polling) |
| Volume slider | Follows the pointer live; commits exactly **one** command when the drag ends — unless a snapshot made the output unavailable mid-drag, in which case the pending value is cancelled (never a retry) |
| **Silenciar salida / micrófono** | Toggles mute for that device |
| Unavailable device | Controls draw disabled and consume the press; never a retry |
| Write failure | A transient status line in the panel; the next snapshot clears it |

Opening the panel forces one `wpctl` refresh (the single on-demand data
load; closing releases the panel's surface back to the bar). While the
event stream is lost, the microphone reads **desconocido** — chips dim
and drop the mute slash, the panel shows a neutral switch — because a
stale "muted" could falsely promise privacy; the next snapshot restores
current truth. If the panel's event feed thread cannot spawn, the
indicators degrade to explicit unavailable states instead of taking the
bar down.

### Media island

The `media` module adds an island with the song and artist of whatever is
actively playing, discovered over MPRIS (D-Bus) — Spotify, Firefox,
mpv, and any compatible player. It exists **only while something plays**:
when playback stops, the island disappears completely and the bar looks
exactly like it did before — no reserved space, ever. Paused players are
tracked internally for the Control Center's playback panel (upcoming);
they take no space in the bar.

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

Playback controls, cover art, and the Control Center player arrive in
the next slices (S3/S4); the island itself stays read-only for now.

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

v1 limitations: history and the DND switch are in-memory only, so a restart
empties both; the center shows six rows at a time (older entries stay in the
history until dismissed); the daemon starts at launch, so after toggling
`[notifications] enabled` restart oh-shell to spawn it; one banner is visible
at a time and D-Bus action buttons remain out of scope.

### Behavior switches (`[behavior]`)

```toml
[behavior]
auto_hide = true               # collapse to a 4px strip on full-width windows
workspace_click_switch = true  # clicking a workspace chip switches to it
```

Click-to-switch takes the keyboard to that monitor's workspace (niri
resolves the index against the focused output, so a click on any
monitor's bar lands on that monitor's workspace). Both switches also
live in the settings panel: auto-hide is not there (edit the file),
the click switch is the **Cambio por click** toggle under
**Comportamiento**.

### What the chips show

- **workspaces** — one chip per workspace; the focused one accented, a
  red dot (`[tokens] urgent`) marks a workspace with a window asking
  for attention.
- **focused_app** — the focused app's icon (icon-only by default); the
  page title shows always when `[module.focused_app] show_title = true`
  — also the **Título de la página** toggle in the settings panel.
- **clock** — `HH:mm · day mon` + a mini month calendar in the popout
  (today accented).
