# F0 Findings — Render Stack Spike

**Verdict: GO.** The frozen stack (smithay-client-toolkit 0.21 + calloop 0.14 +
tiny-skia 0.12 + cosmic-text 0.19, Wayland-only, software rendering) is proven
end to end on niri 26.04: a layer-shell bar renders text, damage tracking keeps
idle CPU at 0.00%, and the footprint is 6.6MB RSS — ~35× smaller than the
running Quickshell instance and ~12× under the 20–60MB target.

## What was verified

- Layer-shell surface (top layer, bottom-anchored, exclusive zone) maps on
  niri; `niri msg layers` shows namespace `oh-shell`.
- tiny-skia pixmap → shm `Argb8888` (RGBA→BGRA byte swap) renders correctly;
  cosmic-text shapes and rasterizes Latin text with swash masks.
- Damage model: draw once on configure → arm nothing → the loop sleeps
  (0 CPU ticks over 5s). `--clock` proves the push path: a calloop timer
  dirties the bar and the frame-callback cycle redraws it.
- 3 unit tests cover BGRA conversion and text drawing without a compositor.

## Lessons that cost time (record them)

1. **cosmic-text 0.19 glyph positioning**: `LayoutGlyph::physical(offset, s)`
   expects `offset` to be the *line's top edge* (`run.line_top`), not the
   baseline (`run.line_y`). Passing `line_y` clips glyphs at the bar bottom.
2. `Buffer::set_text(text, &attrs, shaping, align)` no longer takes
   `font_system`; layout happens later in `shape_until_scroll(font_system, ..)`.
3. calloop's `InsertError` is not `std::error::Error` (no Send/Sync), so
   `anyhow::Context` doesn't apply — use `map_err`.
4. sct 0.21 wires all handlers with `delegate_registry!` +
   `delegate_dispatch2!`; the shipped examples use `blocking_dispatch`, but
   `WaylandSource::insert` integrates cleanly with calloop and handles queue
   flush automatically.

## Known gaps (deferred, by design)

- **Buffer scale**: spike renders native 1x (OH_SHELL_SCALE overrides).
  Scale-2 buffers resample soft through the compositor on scale-1 outputs;
  F1 must implement per-output scale tracking (`scale_factor_changed`) with
  native-resolution buffers on HiDPI.
- **Text raster quality**: RESOLVED for F0 — FreeType + FT_LOAD_TARGET_LIGHT
  (fontconfig's hintslight) now rasterizes all file-backed fonts; measured
  'l' stem column at 99% solid coverage. Remaining vs Qt: Qt Quick's
  distance-field path adds subpixel-positioned edge snapping; ours is
  classic hinted grayscale (the GTK look). Gamma-correct blending/stem
  darkening stays optional future work.
- **Damage granularity**: full-bar `damage_buffer` per draw. Partial damage
  regions are a later optimization once layout is incremental.
- **Buffer churn**: one pooled buffer per draw; a retained-buffer fast path
  when size is unchanged belongs to F1.
- **Text metrics**: cosmic-text fontdb does not resolve generic families via
  fontconfig — the family is pinned to "Noto Sans" explicitly. Vertical
  centering could still be ~1px off vs Qt. Color glyphs (emoji, `Content !=
  Mask`) are skipped.
- **Tray, interactions, auto-hide**: the quickshell config's SNI tray,
  control-center popout, click actions and fullscreen auto-hide are out of
  spike scope (see S7 deferred list).
- **Input region**: the whole 40px strip captures pointer input (same as the
  quickshell PanelWindow). Islands-only input region is F1 polish.
- **Clock is local time** (chrono); the spike has no TZ-independent tests.

## Next step (F1, per the inherited build order)

Core first: TOML config skeleton (semantic model: modules/slots/tokens/
expressions), the stable `Module` trait, and a bar layout that composes
declared modules — still Wayland-only, still software-rendered.
