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

- **Buffer scale**: renders at scale 1; fractional/HiDPI scaling will be
  blurry. F1 must track `scale_factor_changed` and size buffers by scale.
- **Damage granularity**: full-bar `damage_buffer` per draw. Partial damage
  regions are a later optimization once layout is incremental.
- **Buffer churn**: one pooled buffer per draw; a retained-buffer fast path
  when size is unchanged belongs to F1.
- **Text metrics**: vertical centering sits a few px low; revisit with real
  line metrics in F1. Color glyphs (emoji, `Content != Mask`) are skipped.
- **Clock is UTC** (no chrono dependency in the spike).

## Next step (F1, per the inherited build order)

Core first: TOML config skeleton (semantic model: modules/slots/tokens/
expressions), the stable `Module` trait, and a bar layout that composes
declared modules — still Wayland-only, still software-rendered.
