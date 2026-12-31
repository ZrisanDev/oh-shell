# The framed desktop in depth (`[desktop]`)

Implementation reference for the Caelestia-style framed desktop: the rail's
slots, the layer-surface/strip model and its measured costs, the dashboard
and launcher drawers, the hover popouts, and the wallpaper pin. Moved
verbatim from `README.md`; the friendly guide (install, first steps,
settings) lives in the README, and the benchmark evidence lives in the
neighbouring `f*-benchmark.md` files.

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
