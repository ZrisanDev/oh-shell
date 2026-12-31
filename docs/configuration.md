# Configuration reference

The full oh-shell configuration reference, moved from `README.md`. The
friendly guide (install, first steps, settings panel) lives in the
[README](../README.md).

Everything below is the full reference — casual users only need the
settings panel. oh-shell reads a TOML document: the embedded Tokyo Night
default, or `OH_SHELL_CONFIG` (typically `~/.config/oh-shell/config.toml`).
Without the env var, that same home config loads at startup when the file
exists — it is the settings panel's own fallback target, so a choice made
there survives a restart — and the embedded default applies when it does
not. A broken file never exits the shell: it logs the error and degrades
to the embedded default. The file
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

The deeper implementation reference for the framed desktop — the rail's
slots, the strip/surface model with its measured costs, the dashboard and
launcher drawers, the hover popouts and the wallpaper pin — lives in
[docs/desktop-reference.md](desktop-reference.md). Benchmark evidence
per feature lives in the neighbouring `docs/f*-benchmark.md` files.

### What the chips show

- **workspaces** — one chip per workspace; the focused one accented, a
  red dot (`[tokens] urgent`) marks a workspace with a window asking
  for attention.
- **focused_app** — the focused app's icon (icon-only by default); the
  page title shows always when `[module.focused_app] show_title = true`
  — also the **Título de la página** toggle in the settings panel.
- **clock** — `HH:mm · day mon` + a mini month calendar in the popout
  (today accented).
