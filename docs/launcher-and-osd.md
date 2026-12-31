# App launcher and OSD indicators

Implementation and usage reference for `oh-launcher` and the OSD
indicator, moved verbatim from `README.md`. The quick user guide lives
in the [README](../README.md) ("First steps").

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
