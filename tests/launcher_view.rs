//! F12 T3 integration harness for the launcher's themed search view.
//!
//! Mirrors the planned T4 wiring at its crate root — the future
//! `src/bin/oh-launcher/main.rs` declares the same two `#[path]` modules —
//! so `crate::catalog` resolves identically in both crates:
//!
//! ```ignore
//! #[path = "catalog.rs"] mod catalog;
//! #[path = "view.rs"] mod view;
//! ```
//!
//! Run with `cargo test --test launcher_view`. Fixtures live under `/tmp`
//! (never the real config); icon resolution is pinned via explicit roots
//! instead of mutating the process environment.

#[path = "../src/bin/oh-launcher/catalog.rs"]
mod catalog;

#[path = "../src/bin/oh-launcher/view.rs"]
mod view;

use std::path::{Path, PathBuf};

use catalog::{AppEntry, Catalog};
use view::icons::IconCache;
use view::{LauncherView, Status, ViewStyle};

const BG: [u8; 4] = [0x1a, 0x1b, 0x26, 0xff];
const HOVER: [u8; 4] = [0x2f, 0x33, 0x4d, 0xff];
const ACCENT: [u8; 4] = [0x7a, 0xa2, 0xf7, 0xff];
const LIST_TOP: f32 = 47.0;
const ROW_H: f32 = 36.0;
const ICON_X: f32 = 15.0; // ROW_X + offset
const ICON_Y: f32 = 6.0;

// ---------------------------------------------------------------------------
// Fixtures.
// ---------------------------------------------------------------------------

fn entries(prefix: &str, n: usize, icon: &str) -> Vec<AppEntry> {
    (0..n)
        .map(|i| AppEntry {
            id: format!("{}-{}", prefix.to_lowercase(), i),
            name: format!("{} {}", prefix, i),
            icon: icon.to_string(),
            desktop_path: PathBuf::from(format!("/tmp/oh-launcher-view-fixtures/{}.desktop", i)),
            generic: None,
            keywords: Vec::new(),
        })
        .collect()
}

fn view(entries: Vec<AppEntry>) -> LauncherView {
    let mut launcher = LauncherView::new_with(
        ViewStyle::default(),
        1.0,
        IconCache::with_roots(Vec::new(), Vec::new()),
    );
    launcher.set_catalog(Catalog { entries });
    launcher
}

fn px_at(pixmap: &tiny_skia::Pixmap, x: f32, y: f32) -> [u8; 4] {
    let pixel = pixmap.pixel(x as u32, y as u32).expect("sample in bounds");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
}

fn near(a: [u8; 4], b: [u8; 4], tol: u8) -> bool {
    (0..4).all(|i| a[i].abs_diff(b[i]) <= tol)
}

/// Count pixels in a logical-px `rect` that differ from `base` by more than
/// `tol` per channel.
fn count_diff(pixmap: &tiny_skia::Pixmap, rect: [f32; 4], base: [u8; 4], tol: u8) -> usize {
    let [rx, ry, rw, rh] = rect;
    let mut count = 0;
    for y in (ry as u32)..((ry + rh) as u32).min(pixmap.height()) {
        for x in (rx as u32)..((rx + rw) as u32).min(pixmap.width()) {
            if let Some(pixel) = pixmap.pixel(x, y) {
                let c = [pixel.red(), pixel.green(), pixel.blue()];
                if (0..3).any(|i| c[i].abs_diff(base[i]) > tol) {
                    count += 1;
                }
            }
        }
    }
    count
}

/// Isolated icon-theme fixture root under the private TMPDIR.
///
/// Created with one exclusive `mkdir` (mode 0700 via `DirBuilderExt`),
/// retrying the leaf name on `AlreadyExists` collisions. Exclusive creation
/// proves ownership, so the tests' `remove_dir_all` cleanup can never touch
/// a pre-existing path.
fn fixture_dir(tag: &str) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let prefix = format!("oh-launcher-view-{}-{}", std::process::id(), tag);
    let root = (0..64)
        .find_map(|attempt| {
            let candidate = std::env::temp_dir().join(if attempt == 0 {
                prefix.clone()
            } else {
                format!("{}-{}", prefix, attempt)
            });
            match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => Some(candidate),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => panic!("fixture root {}: {error}", candidate.display()),
            }
        })
        .expect("no free fixture root after 64 attempts");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(root.join("icons/hicolor/48x48/apps"))
        .expect("fixture theme dirs");
    root
}

fn write_solid_png(path: &Path, size: u32, rgba: [u8; 4]) {
    let mut pixmap = tiny_skia::Pixmap::new(size, size).expect("pixmap");
    for pixel in pixmap.pixels_mut() {
        *pixel = tiny_skia::PremultipliedColorU8::from_rgba(rgba[0], rgba[1], rgba[2], rgba[3])
            .expect("opaque color");
    }
    std::fs::write(path, pixmap.encode_png().expect("png encode")).expect("fixture write");
}

// ---------------------------------------------------------------------------
// State and search (catalog.rs API).
// ---------------------------------------------------------------------------

#[test]
fn query_search_refreshes_results() {
    let mut launcher = view(
        entries("Firefox", 1, "")
            .into_iter()
            .chain(entries("Files", 1, ""))
            .collect(),
    );
    assert_eq!(launcher.results_len(), 2);
    launcher.set_query("fire");
    assert_eq!(launcher.results_len(), 1);
    assert_eq!(
        launcher.selected_entry().expect("selection").name,
        "Firefox 0"
    );
    launcher.set_query("");
    assert_eq!(launcher.results_len(), 2);
}

#[test]
fn no_applications_status_when_catalog_empty() {
    let mut launcher = view(Vec::new());
    launcher.set_query("");
    let layout = launcher.compute_layout(300.0, 200.0);
    assert_eq!(layout.status, Status::NoApplications);
    assert_eq!(layout.status_text, "No applications installed");
    assert!(layout.rows.is_empty());
}

#[test]
fn no_results_status() {
    let mut launcher = view(entries("Firefox", 2, ""));
    launcher.set_query("zzzz");
    let layout = launcher.compute_layout(300.0, 200.0);
    assert_eq!(layout.status, Status::NoResults);
    assert_eq!(layout.status_text, "No matches");
    assert!(layout.rows.is_empty());
}

#[test]
fn ready_status_lists_rows() {
    let mut launcher = view(entries("App", 5, ""));
    launcher.set_query("");
    let layout = launcher.compute_layout(300.0, 500.0);
    assert_eq!(layout.status, Status::Ready);
    assert_eq!(layout.rows.len(), 5);
    assert_eq!(layout.first_visible, 0);
    assert!(layout.rows[0].selected, "first row is selected by default");
    assert!(!layout.rows[1].selected);
    assert_eq!(layout.rows[0].y, LIST_TOP);
}

// ---------------------------------------------------------------------------
// Keyboard selection and scroll.
// ---------------------------------------------------------------------------

#[test]
fn selection_clamps_at_both_ends() {
    let mut launcher = view(entries("App", 5, ""));
    launcher.move_selection(-3);
    assert_eq!(launcher.selected(), 0);
    launcher.move_selection(999);
    assert_eq!(launcher.selected(), 4);
    launcher.move_selection(-2);
    assert_eq!(launcher.selected(), 2);
}

#[test]
fn set_query_clamps_selection_to_new_results() {
    let mut launcher = view(entries("App", 6, ""));
    launcher.move_selection(5);
    launcher.set_query("zzzz"); // no matches
    assert_eq!(launcher.selected(), 0);
    assert_eq!(launcher.selected_entry(), None);
}

/// Equal-score ties break alphabetically by name even when the catalog was
/// built with entries in an unsorted (fixture) order — the search never
/// relies on the base order being pre-sorted.
#[test]
fn ties_break_alphabetically_on_unsorted_catalog() {
    let fixture_entries = [
        ("zeta-1", "Zeta App"),
        ("alpha-1", "Alpha App"),
        ("beta-1", "Beta App"),
        ("gamma-1", "Gamma App"),
    ]
    .into_iter()
    .map(|(id, name)| AppEntry {
        id: id.to_string(),
        name: name.to_string(),
        icon: String::new(),
        desktop_path: PathBuf::from(format!("/tmp/oh-launcher-view-fixtures/{id}.desktop")),
        generic: None,
        keywords: Vec::new(),
    })
    .collect();
    let mut launcher = view(fixture_entries);
    // "app" is an exact word of every name → all four tie → alphabetical.
    launcher.set_query("app");
    assert_eq!(launcher.results_len(), 4);
    let mut names = Vec::new();
    for row in 0..4 {
        launcher.move_selection(-(launcher.selected() as isize));
        launcher.move_selection(row as isize);
        names.push(
            launcher
                .selected_entry()
                .expect("selection in range")
                .name
                .clone(),
        );
    }
    assert_eq!(
        names,
        vec!["Alpha App", "Beta App", "Gamma App", "Zeta App"]
    );

    // A blank query lists every entry, alphabetically again, not in the
    // unsorted fixture order.
    launcher.set_query("");
    assert_eq!(launcher.results_len(), 4);
    let mut names = Vec::new();
    for row in 0..4 {
        launcher.move_selection(-(launcher.selected() as isize));
        launcher.move_selection(row as isize);
        names.push(
            launcher
                .selected_entry()
                .expect("selection in range")
                .name
                .clone(),
        );
    }
    assert_eq!(
        names,
        vec!["Alpha App", "Beta App", "Gamma App", "Zeta App"]
    );
}

#[test]
fn selection_scrolls_into_view_at_bottom() {
    let mut launcher = view(entries("App", 30, ""));
    launcher.compute_layout(300.0, 200.0); // 153 logical px of list → 4 rows
    launcher.move_selection(8);
    assert_eq!(launcher.selected(), 8);
    let layout = launcher.compute_layout(300.0, 200.0);
    assert_eq!(layout.first_visible, 5);
    let row = &layout
        .rows
        .iter()
        .find(|r| r.selected)
        .expect("selected row");
    assert!(row.y >= layout.list_area[1]);
    assert!(row.y + row.height <= layout.list_area[1] + layout.list_area[3]);
}

#[test]
fn selection_scrolls_back_to_top() {
    let mut launcher = view(entries("App", 30, ""));
    launcher.compute_layout(300.0, 200.0);
    launcher.move_selection(8);
    launcher.move_selection(-99);
    let first_visible = launcher.compute_layout(300.0, 200.0).first_visible;
    assert_eq!(launcher.selected(), 0);
    assert_eq!(first_visible, 0);
}

// ---------------------------------------------------------------------------
// Query caret.
// ---------------------------------------------------------------------------

#[test]
fn caret_clamps_to_char_boundaries() {
    let mut launcher = view(Vec::new());
    launcher.set_query("héllo"); // 'é' is two bytes; caret at end = 6
    assert_eq!(launcher.caret(), 6);
    launcher.set_caret(2); // mid-grapheme → floors to the boundary at 1
    assert_eq!(launcher.caret(), 1);
    launcher.set_caret(999);
    assert_eq!(launcher.caret(), 6);
    launcher.set_caret(0);
    assert_eq!(launcher.caret(), 0);
}

#[test]
fn caret_x_follows_query_text() {
    let mut launcher = view(Vec::new());
    launcher.set_query("ab");
    let at_end = launcher.compute_layout(300.0, 200.0).caret_x;
    launcher.set_caret(0);
    let at_start = launcher.compute_layout(300.0, 200.0).caret_x;
    assert_eq!(at_start, 14.0); // left padding, empty prefix
    assert!(
        at_end > at_start + 4.0,
        "two shaped glyphs must move the caret"
    );
}

#[test]
fn caret_x_stays_logical_at_fractional_scales() {
    let mut launcher = view(Vec::new());
    launcher.set_query("ab");
    let reference = launcher.compute_layout(300.0, 200.0).caret_x - 14.0;
    for scale in [1.5, 2.0] {
        launcher.set_scale(scale);
        let caret_x = launcher.compute_layout(300.0, 200.0).caret_x;
        let advance = caret_x - 14.0;
        assert!(
            (advance - reference).abs() < 2.0,
            "caret advance must stay logical at scale {scale}: {advance} vs {reference}",
        );
    }
}

// ---------------------------------------------------------------------------
// Text fitting.
// ---------------------------------------------------------------------------

#[test]
fn long_name_and_generic_elide() {
    let long_name = "x".repeat(300);
    let long_generic = "g".repeat(120);
    let mut apps = entries("Tiny", 2, "");
    apps[0].name = long_name.clone();
    apps[0].generic = Some(long_generic.clone());
    let mut launcher = view(apps);
    let layout = launcher.compute_layout(300.0, 500.0);
    // search() sorts by name, so locate the rows by content, not index.
    let row = layout
        .rows
        .iter()
        .find(|r| r.generic.is_some())
        .expect("generic row");
    assert!(row.name.ends_with('…'), "long name must elide");
    assert!(
        row.name_w <= layout.width - 50.0 - 14.0,
        "elided name must fit"
    );
    let generic = row.generic.as_deref().expect("generic kept");
    assert!(generic.ends_with('…'));
    assert!(generic.chars().count() < 120);
    // The short row keeps its full text.
    let short = layout
        .rows
        .iter()
        .find(|r| r.generic.is_none())
        .expect("short row");
    assert_eq!(short.name, "Tiny 1");
}

// ---------------------------------------------------------------------------
// Launch-error state.
// ---------------------------------------------------------------------------

#[test]
fn error_banner_lifecycle() {
    let mut launcher = view(entries("App", 2, ""));
    let layout = launcher.compute_layout(300.0, 200.0);
    assert_eq!(layout.error_text, None);
    launcher.set_error("boom: gio failed".to_string());
    let layout = launcher.compute_layout(300.0, 200.0);
    assert_eq!(layout.error_text.as_deref(), Some("boom: gio failed"));
    launcher.clear_error();
    let layout = launcher.compute_layout(300.0, 200.0);
    assert_eq!(layout.error_text, None);
    assert_eq!(launcher.error(), None);
}

// ---------------------------------------------------------------------------
// Fixture root hygiene (exclusive creation, privacy, own-path cleanup).
// ---------------------------------------------------------------------------

#[test]
fn fixture_roots_are_private_exclusive_and_own() {
    use std::os::unix::fs::PermissionsExt;
    // Same pid + tag: the second call must collide and retry to a fresh root,
    // never reuse or remove the first one.
    let first = fixture_dir("collide");
    let second = fixture_dir("collide");
    assert_ne!(first, second, "collision must retry to a fresh root");
    for root in [&first, &second] {
        let mode = std::fs::metadata(root)
            .expect("root exists")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "fixture root must be group/other-private, got {mode:o}"
        );
    }
    // Exclusive creation proved these roots are ours; cleanup touches only them.
    let _ = std::fs::remove_dir_all(&first);
    let _ = std::fs::remove_dir_all(&second);
    assert!(!first.exists());
    assert!(!second.exists());
}

// ---------------------------------------------------------------------------
// Painted output.
// ---------------------------------------------------------------------------

#[test]
fn paint_size_follows_scale() {
    let mut launcher = view(entries("App", 1, ""));
    let pixmap = launcher.paint(200.0, 150.0);
    assert_eq!((pixmap.width(), pixmap.height()), (200, 150));
    launcher.set_scale(2.0);
    let pixmap = launcher.paint(200.0, 150.0);
    assert_eq!((pixmap.width(), pixmap.height()), (400, 300));
    launcher.set_scale(1.5);
    let pixmap = launcher.paint(100.5, 60.0); // fractional surface size
    assert_eq!((pixmap.width(), pixmap.height()), (151, 90));
}

#[test]
fn paint_selection_hover_fill() {
    let mut launcher = view(entries("App", 3, ""));
    launcher.move_selection(1);
    let pixmap = launcher.paint(300.0, 200.0);
    // Below the text baseline, inside the row fill, right of the name.
    let selected = px_at(&pixmap, 280.0, LIST_TOP + ROW_H + ROW_H - 6.0);
    assert!(
        near(selected, HOVER, 2),
        "selected row fill = hover, got {selected:?}"
    );
    let unselected = px_at(&pixmap, 280.0, LIST_TOP + ROW_H - 6.0);
    assert!(
        near(unselected, BG, 2),
        "unselected row stays background, got {unselected:?}"
    );
}

#[test]
fn paint_caret_accent_bar() {
    let mut launcher = view(Vec::new());
    launcher.set_query("a");
    let layout = launcher.compute_layout(300.0, 200.0);
    let caret_x = layout.caret_x;
    let caret_mid = layout.caret_y + layout.caret_h / 2.0;
    let pixmap = launcher.paint(300.0, 200.0);
    let caret = px_at(&pixmap, caret_x + 1.0, caret_mid);
    assert!(near(caret, ACCENT, 2), "caret bar = accent, got {caret:?}");
    launcher.set_caret_visible(false);
    let pixmap = launcher.paint(300.0, 200.0);
    let hidden = px_at(&pixmap, caret_x + 1.0, caret_mid);
    assert!(
        near(hidden, BG, 2),
        "hidden caret leaves background, got {hidden:?}"
    );
}

#[test]
fn paint_query_text_present() {
    let mut launcher = view(Vec::new());
    launcher.set_query("search me");
    let pixmap = launcher.paint(300.0, 200.0);
    let glyph_pixels = count_diff(&pixmap, [14.0, 10.0, 250.0, 24.0], BG, 8);
    assert!(
        glyph_pixels > 10,
        "query text must be painted, got {glyph_pixels}"
    );
}

#[test]
fn paint_no_matches_message_present() {
    let mut launcher = view(entries("Firefox", 2, ""));
    launcher.set_query("zzzz");
    let pixmap = launcher.paint(300.0, 200.0);
    let message_pixels = count_diff(&pixmap, [0.0, LIST_TOP, 300.0, 200.0 - LIST_TOP], BG, 8);
    assert!(
        message_pixels > 10,
        "status message must be painted, got {message_pixels}"
    );
}

#[test]
fn paint_png_icon_from_theme_root() {
    let dir = fixture_dir("png");
    write_solid_png(
        &dir.join("icons/hicolor/48x48/apps/teal.png"),
        48,
        [0x11, 0xaa, 0x88, 0xff],
    );
    let mut launcher = LauncherView::new_with(
        ViewStyle::default(),
        1.0,
        IconCache::with_roots(vec![dir.join("icons")], Vec::new()),
    );
    launcher.set_catalog(Catalog {
        entries: entries("TealApp", 1, "teal"),
    });
    let pixmap = launcher.paint(300.0, 200.0);
    let center = px_at(&pixmap, ICON_X + 12.0, LIST_TOP + ICON_Y + 12.0);
    assert!(
        near(center, [0x11, 0xaa, 0x88, 0xff], 3),
        "theme icon drawn, got {center:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn paint_svg_icon_absolute_path() {
    let dir = fixture_dir("svg");
    let path = dir.join("solid.svg");
    std::fs::write(
        &path,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"48\" height=\"48\">\
         <rect width=\"48\" height=\"48\" fill=\"#aa2244\"/></svg>",
    )
    .expect("fixture svg");
    let mut launcher = view(entries("SvgApp", 1, path.to_str().expect("utf8 tmp path")));
    let pixmap = launcher.paint(300.0, 200.0);
    let center = px_at(&pixmap, ICON_X + 12.0, LIST_TOP + ICON_Y + 12.0);
    assert!(
        near(center, [0xaa, 0x22, 0x44, 0xff], 3),
        "svg icon drawn, got {center:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn paint_tile_fallback_when_icon_missing() {
    let mut launcher = view(entries("Mystery", 1, "no-such-icon"));
    let layout = launcher.compute_layout(300.0, 500.0);
    let row = &layout.rows[0];
    assert!(!row.icon_found);
    assert_eq!(row.tile_char, 'M');
    let pixmap = launcher.paint(300.0, 200.0);
    let corner = px_at(&pixmap, ICON_X + 4.0, LIST_TOP + ICON_Y + 4.0);
    assert!(near(corner, HOVER, 2), "tile fill = hover, got {corner:?}");
    // An empty Icon= value takes the same path.
    let mut launcher = view(entries("Blank", 1, ""));
    assert!(!launcher.compute_layout(300.0, 500.0).rows[0].icon_found);
}

#[test]
fn paint_error_banner_urgent_strip() {
    let mut launcher = view(entries("App", 2, ""));
    let pixmap = launcher.paint(300.0, 200.0);
    let banner = [0.0, 200.0 - 26.0, 300.0, 26.0];
    assert_eq!(
        count_diff(&pixmap, banner, BG, 8),
        0,
        "no banner without an error"
    );
    launcher.set_error("boom: gio failed".to_string());
    let pixmap = launcher.paint(300.0, 200.0);
    assert!(
        count_diff(&pixmap, banner, BG, 8) > 10,
        "error banner must be painted",
    );
}

#[test]
fn paint_selected_row_visible_after_scroll() {
    let mut launcher = view(entries("App", 30, ""));
    launcher.compute_layout(300.0, 200.0);
    launcher.move_selection(8);
    let pixmap = launcher.paint(300.0, 200.0);
    let hover_pixels = count_diff(&pixmap, [0.0, LIST_TOP, 300.0, 200.0 - LIST_TOP], BG, 4);
    assert!(
        hover_pixels > 100,
        "selection must remain visible, got {hover_pixels}"
    );
}
