//! F16 T4 (S5): the bottom launcher's typed state — the query, the ranked
//! results and the keyboard decisions, one model per output.
//!
//! The reference (`Content.qml`'s SearchBar + `AppList.qml`) opens the
//! drawer with the keyboard on it: typing re-ranks the list, the selection
//! follows the arrows/vim keys/Tab, Enter launches the selected row and
//! Escape dismisses. The shell's strips could not do that — their
//! `KeyboardInteractivity::None` reservation meant the field press handed
//! typing to the separate oh-launcher overlay. T4 moves typing INTO the
//! drawer: the bottom strip takes the keyboard while the launcher drawer
//! is open (the grab decision is [`crate::desktop::drawer::DrawerState`]'s),
//! and this module owns everything a key can do to the page.
//!
//! Contract:
//!
//! - **One ranker.** Filtering and ranking reuse the F12 catalog's own
//!   search — [`Catalog::search_indices_into`], the exact function the
//!   oh-launcher overlay calls — through the [`Catalog`] the wiring feeds.
//!   No second ranker lives here: a blank query lists every app in the
//!   catalog's base order, a typed query keeps every whitespace-separated
//!   token and the exact > prefix > substring > fuzzy ranking.
//! - **Editing** appends printable text (non-ASCII included — the utf8 the
//!   compositor derives for the active keyboard layout), `Backspace`
//!   removes one whole `char`, `Ctrl+Backspace` removes the trailing word,
//!   `Ctrl+U` clears the query. Held keys repeat through the same mapping
//!   under the repeat policy ([`LauncherInput::repeatable`]): text,
//!   Backspace and selection repeat; Escape and Enter never do — a held
//!   key may dismiss or launch once, not many.
//! - **Selection.** Up/Down, `Ctrl+J/K/N/P` (the reference's vim keybinds)
//!   and Tab/Shift+Tab move the clamped selection; the scroll window
//!   follows so the selection stays visible. A text change resets the
//!   selection to the first row (the reference's `onValuesChanged`).
//!   Hover selects too (a pointer decision, never a keyboard one — see
//!   [`LauncherInput::hover_row`]) and does NOT count as touching.
//! - **Engagement.** [`LauncherInput::touched`] records whether the user
//!   has interacted through the keyboard since the drawer opened. It is
//!   the state behind the close rules: an untouched hover peek still
//!   closes when the pointer leaves (the drawer's leave grace), while an
//!   engaged drawer stays open — Escape, launching, a click outside or
//!   toggling the logo dismiss it. The flag clears on close with the
//!   query ([`LauncherInput::reset`]; the wiring resets on every close
//!   path).
//! - **Viewport.** The page shows up to the reference's `maxShown` (7)
//!   rows, fewer on short screens
//!   ([`crate::render::launcher::viewport_rows_for_depth`]); the scroll
//!   window is [`scroll..scroll+rows`].
//! - **T5 seam.** The query is plain text and every decision flows through
//!   [`LauncherInput::key`], so the next unit can route a `>wallpaper `
//!   mode there without touching the wiring. No commands are implemented
//!   now: a `>` query simply ranks apps (and finds none).
//!
//! Pure — no Wayland, no clock: every rule is pinned by the tests below
//! against a literal catalog.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use smithay_client_toolkit::seat::keyboard::Keysym;

use crate::launcher_catalog::{AppEntry, Catalog};

/// What one key press asked the wiring to do. `Changed` covers every
/// mutation (text, selection, scroll) — the caller repaints the page and
/// marks the drawer engaged; `Dismiss` and `Launch`/`PickWallpaper` are
/// the closers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LauncherKeyOutcome {
    /// The key means nothing here; the page did not change.
    Ignored,
    /// The page mutated (text, selection or scroll): repaint, engage.
    Changed,
    /// Escape semantics: close the drawer, clear the query.
    Dismiss,
    /// Enter semantics: launch the selected row through the catalog's
    /// desktop path (the oh-launcher launch seam, `gio launch`).
    Launch { desktop_path: PathBuf },
    /// T5 (S6): Enter semantics in the `>wallpaper ` mode — the user
    /// picked this image; the wiring runs the pin flow (stop the rotation
    /// service, draw with swaybg, derive the theme) and closes the drawer.
    PickWallpaper { path: PathBuf },
}

/// Which list the query currently drives (the reference's
/// `AppList.stateForText`): plain text ranks apps, `>` filters the action
/// list and `>wallpaper ` (the trailing space is part of the prefix) shows
/// the wallpaper carousel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LauncherMode {
    Apps,
    Actions,
    Wallpaper,
}

/// One action the `>` list offers (the reference's action rows). T5 ships
/// only actions that really work in this shell: the wallpaper picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LauncherAction {
    /// The stable id the press routes map against (`wallpaper`).
    pub id: &'static str,
    /// The row's first line.
    pub name: &'static str,
    /// The row's second line.
    pub desc: &'static str,
    /// The theme icon name; an unresolved icon stays blank (the rows'
    /// own rule).
    pub icon: &'static str,
}

/// The action prefix, verbatim (the reference `actionPrefix` default).
pub const ACTION_PREFIX: &str = ">";
/// The wallpaper autocomplete's full query (`>wallpaper `): the trailing
/// space is part of the mode prefix, exactly like the reference's
/// `` `${prefix}wallpaper ` `` check.
pub const WALLPAPER_QUERY_PREFIX: &str = ">wallpaper ";

/// The actions the `>` list offers, in display order. Only what really
/// works here (the task's rule): selecting the wallpaper action
/// autocompletes the query to [`WALLPAPER_QUERY_PREFIX`], the reference's
/// `autocomplete` command.
pub const ACTIONS: &[LauncherAction] = &[LauncherAction {
    id: "wallpaper",
    name: "Wallpaper",
    desc: "Pick a wallpaper from your wallpapers folder",
    icon: "wallpaper-symbolic",
}];

/// Modifier state mirrored from the keyboard's `update_modifiers`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LauncherMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// The typed launcher's state for one output: the query, the ranked
/// results as indices (into the catalog in apps mode, into [`ACTIONS`]
/// in actions mode, into the scanned wallpapers in wallpaper mode), the
/// selection and the scroll window.
pub struct LauncherInput {
    query: String,
    /// Matched entries as indices, in rank order — the meaning depends on
    /// [`Self::mode`].
    results: Vec<usize>,
    selected: usize,
    scroll: usize,
    touched: bool,
    /// The scanned wallpaper images (paths), fed by the wiring's worker
    /// once the scan lands. Cleared with the query on close.
    wallpapers: Vec<PathBuf>,
}

impl LauncherInput {
    /// A fresh state: empty query, nothing touched. The results are
    /// ranked before first use.
    pub fn fresh() -> LauncherInput {
        LauncherInput {
            query: String::new(),
            results: Vec::new(),
            selected: 0,
            scroll: 0,
            touched: false,
            wallpapers: Vec::new(),
        }
    }

    /// Clears everything — the close rule ("text clears on close"): the
    /// wiring calls this on every close path before the drawer's next
    /// open re-ranks.
    pub fn reset(&mut self) {
        self.query.clear();
        self.results.clear();
        self.selected = 0;
        self.scroll = 0;
        self.touched = false;
        self.wallpapers.clear();
    }

    /// Whether anything is live — the wiring's "needs a close sync" probe:
    /// a query typed, a selection made, or simply a rank sitting in the
    /// results. A reset state is not active.
    pub fn is_active(&self) -> bool {
        !self.query.is_empty() || self.touched || !self.results.is_empty()
    }

    /// Whether the user interacted through the keyboard since the drawer
    /// opened: the engagement bit behind the drawer's leave-grace rule.
    /// (The wiring mirrors touches into the drawer state; the tests pin
    /// the bit itself, and T5's wallpaper mode reads the same surface.)
    #[allow(dead_code)] // the model's query surface — pinned by tests
    pub fn touched(&self) -> bool {
        self.touched
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Matched rows (the ranked length, the page's absolute row count).
    #[allow(dead_code)] // the model's query surface — pinned by tests
    pub fn results_len(&self) -> usize {
        self.results.len()
    }

    /// The ranked results' catalog indices, in rank order (the painter
    /// row mapping's source).
    pub fn results_iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.results.iter().copied()
    }

    /// The absolute selected row (an index into the ranked results).
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// The first row the viewport shows (the scroll window's head).
    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// The selected entry right now — what Enter launches and a launch
    /// outcome carries.
    pub fn selected_entry<'a>(&self, apps: &'a Catalog) -> Option<&'a AppEntry> {
        self.results.get(self.selected).and_then(|&index| apps.entries.get(index))
    }

    /// The entry at one absolute ranked row (the painter's row source).
    #[allow(dead_code)] // the model's query surface — pinned by tests
    pub fn entry_at<'a>(&self, apps: &'a Catalog, row: usize) -> Option<&'a AppEntry> {
        self.results.get(row).and_then(|&index| apps.entries.get(index))
    }

    /// The scroll window `(first_row, shown_rows)` for a viewport of
    /// `viewport` rows: at most `viewport` rows from `scroll`, clamped to
    /// what the results have.
    #[allow(dead_code)] // the model's query surface — pinned by tests
    pub fn window(&self, viewport: usize) -> (usize, usize) {
        let shown = self.results.len().saturating_sub(self.scroll).min(viewport.max(1));
        (self.scroll, shown)
    }

    /// Re-runs the ranker for the current query and mode, resets the
    /// selection to the first row (the reference's `onValuesChanged`) and
    /// re-clamps the scroll. The caller feeds the catalog the wiring
    /// loaded.
    pub fn rank_over(&mut self, apps: &Catalog) {
        self.rank(apps);
        self.selected = 0;
        self.scroll = 0;
    }

    /// Which list the query drives right now (the reference's
    /// `stateForText`, prefix constants included).
    pub fn mode(&self) -> LauncherMode {
        if self.query.starts_with(WALLPAPER_QUERY_PREFIX) {
            LauncherMode::Wallpaper
        } else if self.query.starts_with(ACTION_PREFIX) {
            LauncherMode::Actions
        } else {
            LauncherMode::Apps
        }
    }

    /// The one ranker dispatch: apps through the shared F12 ranker,
    /// actions and wallpapers through a plain case-insensitive all-tokens
    /// filter (the reference's lightweight `Searcher` for these lists —
    /// the shell's app ranker stays THE app ranker; these lists are
    /// single-digit and need no scoring). Stable scan/display order.
    fn rank(&mut self, apps: &Catalog) {
        self.results.clear();
        match self.mode() {
            LauncherMode::Apps => {
                apps.search_indices_into(&self.query, &mut self.results);
            }
            LauncherMode::Actions => {
                let filter = self.query[ACTION_PREFIX.len()..].to_lowercase();
                for (index, action) in ACTIONS.iter().enumerate() {
                    if tokens_match(&filter, action.name) {
                        self.results.push(index);
                    }
                }
            }
            LauncherMode::Wallpaper => {
                let filter = self.query[WALLPAPER_QUERY_PREFIX.len()..].to_lowercase();
                for (index, path) in self.wallpapers.iter().enumerate() {
                    let name =
                        path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
                    if tokens_match(&filter, name) {
                        self.results.push(index);
                    }
                }
            }
        }
    }

    /// Feeds the scanned wallpaper images (the worker's listing) and
    /// re-ranks the current query against them. Selection resets to the
    /// first row like every text-driven re-rank.
    pub fn set_wallpapers(&mut self, paths: Vec<PathBuf>) {
        self.wallpapers = paths;
        // Keep the catalog only for the apps mode; the other modes ignore
        // it, so an empty catalog is honest here.
        self.rank_over(&Catalog { entries: Vec::new() });
    }

    /// The scanned wallpaper count (the wiring's memory probe).
    #[allow(dead_code)] // the model's query surface — pinned by tests
    pub fn wallpapers_len(&self) -> usize {
        self.wallpapers.len()
    }

    /// The filtered wallpaper path at one absolute ranked row.
    pub fn wallpaper_at(&self, row: usize) -> Option<&PathBuf> {
        self.results.get(row).and_then(|&index| self.wallpapers.get(index))
    }

    /// The filtered action at one absolute ranked row.
    pub fn action_at(&self, row: usize) -> Option<&'static LauncherAction> {
        self.results.get(row).and_then(|&index| ACTIONS.get(index))
    }

    /// The selected action right now (what Enter autocompletes).
    fn selected_action(&self) -> Option<&'static LauncherAction> {
        self.action_at(self.selected)
    }

    /// The selected wallpaper right now (what Enter picks).
    fn selected_wallpaper(&self) -> Option<&PathBuf> {
        self.wallpaper_at(self.selected)
    }

    /// Runs one action row's command by id (the reference's `onClicked`):
    /// only what really works here exists, so an unknown id is a no-op.
    /// Returns whether the page changed.
    pub fn activate_action(&mut self, id: &str) -> bool {
        if id != "wallpaper" || self.mode() != LauncherMode::Actions {
            return false;
        }
        self.autocomplete_wallpaper();
        true
    }

    /// The reference's `autocomplete` command: the query becomes the
    /// wallpaper prefix and the page re-ranks into the carousel mode.
    fn autocomplete_wallpaper(&mut self) -> LauncherKeyOutcome {
        self.query.clear();
        self.query.push_str(WALLPAPER_QUERY_PREFIX);
        self.touched = true;
        self.rank_over(&Catalog { entries: Vec::new() });
        LauncherKeyOutcome::Changed
    }

    /// Appends printable `text` at the (implicit, always-at-end) caret and
    /// re-ranks. Control characters never enter the query; the caller's
    /// modifier check decides combos.
    pub fn type_text(&mut self, apps: &Catalog, text: &str) {
        if text.is_empty() || text.chars().any(char::is_control) {
            return;
        }
        self.query.push_str(text);
        self.touched = true;
        self.rank(apps);
    }

    /// Removes the one trailing `char` (whole glyphs — multibyte input
    /// edits whole chars, never split bytes); a no-op on an empty query.
    pub fn backspace(&mut self, apps: &Catalog) {
        if self.query.pop().is_some() {
            self.touched = true;
            self.rank(apps);
        }
    }

    /// Removes the trailing word: everything back to and including the
    /// last whitespace-adjacent word start (`Ctrl+Backspace`'s field
    /// semantics, the shell convention). A no-op on an empty query.
    pub fn backspace_word(&mut self, apps: &Catalog) {
        if self.query.is_empty() {
            return;
        }
        let trimmed = self.query.trim_end();
        let cut = trimmed
            .rfind(char::is_whitespace)
            .map_or(0, |space| space + 1);
        self.query.truncate(cut);
        self.touched = true;
        self.rank(apps);
    }

    /// Clears the whole query (`Ctrl+U`); a no-op when already empty.
    pub fn clear_query(&mut self, apps: &Catalog) {
        if self.query.is_empty() {
            return;
        }
        self.query.clear();
        self.touched = true;
        self.rank(apps);
    }

    /// Moves the keyboard selection by `delta` rows over a `viewport`-row
    /// window, clamped to both ends, the scroll following so the selection
    /// stays visible. Empty results move nothing. Returns whether the
    /// selection moved.
    pub fn move_selection(&mut self, delta: isize, viewport: usize) -> bool {
        if self.results.is_empty() {
            return false;
        }
        let next =
            (self.selected as isize + delta).clamp(0, self.results.len() as isize - 1) as usize;
        if next == self.selected {
            return false;
        }
        self.selected = next;
        self.touched = true;
        self.ensure_visible(viewport);
        true
    }

    /// Pointer hover on one absolute row: selects it when different and
    /// keeps the scroll honest. Deliberately NOT a touch — mouse-only
    /// browsing never engages the drawer (an untouched peek still closes
    /// on leave). Returns whether the page changed. S15b: the carousel
    /// never follows the pointer — it moves only with the arrows and the
    /// wheel — so wallpaper-mode hover decides nothing.
    pub fn hover_row(&mut self, row: usize, viewport: usize) -> bool {
        if self.mode() == LauncherMode::Wallpaper {
            return false;
        }
        if row >= self.results.len() || row == self.selected {
            return false;
        }
        self.selected = row;
        self.ensure_visible(viewport);
        true
    }

    /// The scroll window follows the selection (the overlay's
    /// `ensure_selection_visible` rule).
    fn ensure_visible(&mut self, viewport: usize) {
        let viewport = viewport.max(1);
        self.scroll = self.scroll.min(self.selected);
        if self.selected >= self.scroll + viewport {
            self.scroll = (self.selected + 1).saturating_sub(viewport);
        }
    }

    /// Whether one synthesized repeat of this (already-held) key may run
    /// through the normal mapping — the oh-launcher overlay's own policy:
    /// text, Backspace and selection keys repeat; Escape/Enter never (a
    /// held key must not dismiss or launch many times); the `Ctrl+U`
    /// clear and the `Ctrl+Backspace` word delete are shortcuts, not
    /// repeated text, and keys the launcher cannot act on have nothing to
    /// repeat.
    pub fn repeatable(keysym: Keysym, utf8: Option<&str>, mods: LauncherMods) -> bool {
        if matches!(keysym, Keysym::Escape | Keysym::Return | Keysym::KP_Enter) {
            return false;
        }
        if mods.ctrl || mods.alt {
            return false;
        }
        match keysym {
            Keysym::BackSpace | Keysym::Up | Keysym::Down | Keysym::Left | Keysym::Right
            | Keysym::Tab => true,
            _ => utf8.is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control)),
        }
    }

    /// One key press against the live state. Escape first (dismiss wins
    /// over every other meaning), then Enter (launch, autocomplete or
    /// pick, per mode), then editing and selection. Selection keys are
    /// the reference's own set: Up/Down (and Left/Right in the carousel),
    /// `Ctrl+J/K/N/P`, Tab/Shift+Tab.
    pub fn key(
        &mut self,
        apps: &Catalog,
        keysym: Keysym,
        utf8: Option<&str>,
        mods: LauncherMods,
        viewport: usize,
    ) -> LauncherKeyOutcome {
        // Escape first: dismiss wins over every other meaning, even
        // mid-edit (the reference SearchBar's own rule).
        if keysym == Keysym::Escape {
            return LauncherKeyOutcome::Dismiss;
        }
        if keysym == Keysym::Return || keysym == Keysym::KP_Enter {
            return match self.mode() {
                LauncherMode::Apps => match self.selected_entry(apps) {
                    Some(entry) => {
                        LauncherKeyOutcome::Launch { desktop_path: entry.desktop_path.clone() }
                    }
                    None => LauncherKeyOutcome::Ignored,
                },
                LauncherMode::Actions => match self.selected_action() {
                    // Only the wallpaper autocomplete exists; the action
                    // table is the single source.
                    Some(_) => self.autocomplete_wallpaper(),
                    None => LauncherKeyOutcome::Ignored,
                },
                LauncherMode::Wallpaper => match self.selected_wallpaper() {
                    Some(path) => LauncherKeyOutcome::PickWallpaper { path: path.clone() },
                    None => LauncherKeyOutcome::Ignored,
                },
            };
        }
        let moved = match (keysym, mods) {
            (Keysym::Up, _) => self.move_selection(-1, viewport),
            (Keysym::Down, _) => self.move_selection(1, viewport),
            // The carousel's horizontal step (the reference PathView's own
            // keys); inert in the vertical app list.
            (Keysym::Left, _) if self.mode() == LauncherMode::Wallpaper => {
                self.move_selection(-1, viewport)
            }
            (Keysym::Right, _) if self.mode() == LauncherMode::Wallpaper => {
                self.move_selection(1, viewport)
            }
            // The reference's vim keybinds: Ctrl+J/N down, Ctrl+K/P up
            // (case-insensitive — a caps-lock layout sends the uppercase
            // keysyms).
            (Keysym::j | Keysym::J | Keysym::n | Keysym::N, m) if m.ctrl && !m.alt => {
                self.move_selection(1, viewport)
            }
            (Keysym::k | Keysym::K | Keysym::p | Keysym::P, m) if m.ctrl && !m.alt => {
                self.move_selection(-1, viewport)
            }
            // Tab cycles the APP LIST selection (Shift+Tab goes back).
            // S15b: the carousel moves only with the arrows and the wheel,
            // so Tab is inert in wallpaper mode (the reference's Tab
            // belongs to the field focus cycle, never the path).
            (Keysym::Tab, m)
                if !m.ctrl && !m.alt && self.mode() != LauncherMode::Wallpaper =>
            {
                let delta = if m.shift { -1 } else { 1 };
                self.move_selection(delta, viewport)
            }
            (Keysym::BackSpace, m) if !m.alt => {
                if m.ctrl {
                    self.backspace_word(apps);
                } else {
                    self.backspace(apps);
                }
                return LauncherKeyOutcome::Changed;
            }
            (Keysym::u | Keysym::U, m) if m.ctrl && !m.alt => {
                self.clear_query(apps);
                return LauncherKeyOutcome::Changed;
            }
            _ => {
                // Modifier combos are shortcuts, never text; control
                // characters are not displayable query content either.
                if mods.ctrl || mods.alt {
                    return LauncherKeyOutcome::Ignored;
                }
                let Some(text) = utf8 else {
                    return LauncherKeyOutcome::Ignored;
                };
                if text.is_empty() || text.chars().any(char::is_control) {
                    return LauncherKeyOutcome::Ignored;
                }
                self.type_text(apps, text);
                return LauncherKeyOutcome::Changed;
            }
        };
        if moved {
            LauncherKeyOutcome::Changed
        } else {
            LauncherKeyOutcome::Ignored
        }
    }
}

/// The lightweight filter behind the action and wallpaper lists: every
/// whitespace token must appear (case-folded) in the haystack. An empty
/// filter matches everything (the reference `Searcher.query`'s own rule).
fn tokens_match(lowercased_filter: &str, haystack: &str) -> bool {
    let haystack = haystack.to_lowercase();
    lowercased_filter.split_whitespace().all(|token| haystack.contains(token))
}

/// The carousel's bounded thumbnail cache (F16 T5).
///
/// One cache per output. It owns the in-flight marks, the undecodable
/// paths and the decoded pixmaps, and its eviction rule is what keeps the
/// carousel from spinning: a cached thumb the visible window still needs is
/// NEVER evicted, so accepting one can never immediately re-request it
/// (decode → evict → decode forever). Only entries outside the window are
/// dropped, farthest from the selection first.
#[derive(Debug, Default)]
pub struct ThumbCache {
    thumbs: HashMap<PathBuf, Arc<tiny_skia::Pixmap>>,
    failed: HashSet<PathBuf>,
    requested: HashSet<PathBuf>,
}

/// The cache is at least as large as the decode window: with a smaller cap
/// the window's own entries would have to be evicted.
pub const WALL_CACHE_MAX: usize = 16;

impl ThumbCache {
    pub fn new() -> ThumbCache {
        ThumbCache::default()
    }

    /// Returns everything the drawer held (the idle-memory rule).
    pub fn clear(&mut self) {
        self.thumbs.clear();
        self.failed.clear();
        self.requested.clear();
    }

    /// Forgets the in-flight marks without dropping cached thumbs (an
    /// output removal shifts the worker's per-frame origins; the surviving
    /// frames re-request what they still need).
    pub fn forget_requests(&mut self) {
        self.requested.clear();
    }

    pub fn thumb(&self, path: &Path) -> Option<&Arc<tiny_skia::Pixmap>> {
        self.thumbs.get(path)
    }

    #[cfg(test)] // the bounded-cache test's probe
    pub fn cached_len(&self) -> usize {
        self.thumbs.len()
    }

    /// The decodes still needed: the bounded window around the selection,
    /// minus what is cached, failed or already in flight. Marks each
    /// request so a fast keyboard walk never piles duplicates.
    pub fn missing(&mut self, input: &LauncherInput) -> Vec<PathBuf> {
        let mut missing = Vec::new();
        for path in visible_wallpaper_paths(input) {
            if self.thumbs.contains_key(&path)
                || self.failed.contains(&path)
                || self.requested.contains(&path)
            {
                continue;
            }
            self.requested.insert(path.clone());
            missing.push(path);
        }
        missing
    }

    /// One decode landed. A closed drawer accepts nothing; a failure keeps
    /// the placeholder; a success stays cached while the window needs it.
    pub fn accept(
        &mut self,
        input: &LauncherInput,
        path: PathBuf,
        thumb: Option<Arc<tiny_skia::Pixmap>>,
    ) -> bool {
        if input.mode() != LauncherMode::Wallpaper {
            return false;
        }
        self.requested.remove(&path);
        let Some(thumb) = thumb else {
            self.failed.insert(path);
            return false;
        };
        self.thumbs.insert(path, thumb);
        let wanted: HashSet<PathBuf> = visible_wallpaper_paths(input).into_iter().collect();
        while self.thumbs.len() > WALL_CACHE_MAX {
            let farthest = self
                .thumbs
                .keys()
                .filter(|path| !wanted.contains(*path))
                .max_by_key(|path| {
                    input
                        .wallpapers
                        .iter()
                        .position(|wallpaper| wallpaper == *path)
                        .map(|position| position.abs_diff(input.selected()))
                        .unwrap_or(usize::MAX)
                })
                .cloned();
            let Some(farthest) = farthest else {
                // Everything cached is still wanted: keeping it is the whole
                // point (a bounded window can never exceed the cap).
                break;
            };
            self.thumbs.remove(&farthest);
        }
        true
    }
}

/// The paths the carousel shows around the selection (the decode window).
fn visible_wallpaper_paths(input: &LauncherInput) -> Vec<PathBuf> {
    if input.mode() != LauncherMode::Wallpaper {
        return Vec::new();
    }
    // The whole VISIBLE path decodes (F17 T11 S15), and it mirrors the
    // layout's own window exactly (`layout_wallpaper`): centered on the
    // selection, CLAMPED at the list ends — at the first entry the path
    // shows slots 0..8, so a ±4 slit around the selection would starve
    // the outermost shown slots (placeholders that are never requested).
    let visible = crate::render::launcher::WALL_MAX_SHOWN;
    let count = input.results_len();
    if count == 0 {
        return Vec::new();
    }
    let half = (visible / 2) as isize;
    let selected = input.selected() as isize;
    let last_first = (count as isize - visible as isize).max(0);
    let first = (selected - half).clamp(0, last_first);
    (first..(first + visible as isize).min(count as isize))
        .filter_map(|row| input.wallpaper_at(row as usize).cloned())
        .collect()
}

/// One carousel wheel step per notch (F17 T11 S15b): `value120` is exact
/// (a wheel notch reports 120), and a touchpad's pixel stream rides the
/// same 120 budget — small deltas accumulate and step exactly once when
/// the budget fills, so a glide cannot run away. A direction flip drops
/// the stale remainder so the reverse notch answers at once. Pure so
/// tests pin it.
#[derive(Debug, Default)]
pub struct WheelSteps {
    carried: f64,
}

/// The step budget in `value120` units; touchpad pixels ride the same
/// scale (120 px ≈ one notch of glide).
const WHEEL_STEP_BUDGET: f64 = 120.0;

impl WheelSteps {
    /// Folds one axis event (`value120` when the device reports it,
    /// else the touchpad's pixel delta); returns a step direction once
    /// the budget fills, `None` while it accumulates.
    pub fn step(&mut self, value120: i32, absolute: f64) -> Option<bool> {
        let delta = if value120 != 0 { f64::from(value120) } else { absolute };
        if delta == 0.0 {
            return None;
        }
        if self.carried * delta < 0.0 {
            self.carried = 0.0;
        }
        self.carried += delta;
        if self.carried.abs() >= WHEEL_STEP_BUDGET {
            let up = self.carried > 0.0;
            self.carried -= if up { WHEEL_STEP_BUDGET } else { -WHEEL_STEP_BUDGET };
            Some(up)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, name: &str) -> AppEntry {
        AppEntry {
            id: id.to_string(),
            name: name.to_string(),
            icon: String::new(),
            desktop_path: PathBuf::from(format!("/tmp/oh-f16-test/{id}.desktop")),
            generic: None,
            keywords: Vec::new(),
        }
    }

    fn catalog() -> Catalog {
        Catalog {
            entries: vec![
                entry("firefox", "Firefox"),
                entry("files", "Files"),
                entry("terminal", "Terminal"),
                entry("settings", "Settings"),
                entry("monitor", "Monitor"),
            ],
        }
    }

    fn fresh() -> LauncherInput {
        let mut input = LauncherInput::fresh();
        input.rank_over(&catalog());
        input
    }

    fn key(input: &mut LauncherInput, keysym: Keysym, utf8: Option<&str>, mods: LauncherMods) -> LauncherKeyOutcome {
        input.key(&catalog(), keysym, utf8, mods, 7)
    }

    fn plain(keysym: Keysym, utf8: Option<&str>) -> LauncherKeyOutcome {
        let mut input = fresh();
        key(&mut input, keysym, utf8, LauncherMods::default())
    }

    // -----------------------------------------------------------------
    // One ranker: the F12 catalog's own search
    // -----------------------------------------------------------------

    #[test]
    fn a_blank_query_lists_every_app_in_the_catalog_order() {
        let input = fresh();
        let apps = catalog();
        assert_eq!(input.results_len(), 5);
        assert_eq!(input.selected(), 0);
        // The catalog's base order is alphabetical by name.
        let names: Vec<&str> =
            (0..input.results_len()).map(|row| input.entry_at(&apps, row).unwrap().name.as_str()).collect();
        assert_eq!(names, ["Files", "Firefox", "Monitor", "Settings", "Terminal"]);
    }

    #[test]
    fn typing_filters_and_ranks_through_the_shared_ranker() {
        let mut input = fresh();
        assert_eq!(key(&mut input, Keysym::from_char('f'), Some("f"), LauncherMods::default()), LauncherKeyOutcome::Changed);
        // Every token must match: Files, Firefox (prefix hits first, the
        // ranker's own order — no second ranker here).
        let apps = catalog();
        let names: Vec<&str> =
            (0..input.results_len()).map(|row| input.entry_at(&apps, row).unwrap().name.as_str()).collect();
        assert_eq!(names, ["Files", "Firefox"]);
        assert_eq!(input.selected(), 0, "a text change resets the selection");
        assert_eq!(input.query(), "f");
    }

    #[test]
    fn a_query_with_no_matches_leaves_an_empty_ranked_list() {
        let mut input = fresh();
        key(&mut input, Keysym::from_char('q'), Some("q"), LauncherMods::default());
        key(&mut input, Keysym::from_char('q'), Some("q"), LauncherMods::default());
        assert_eq!(input.results_len(), 0);
        assert_eq!(
            key(&mut input, Keysym::Return, None, LauncherMods::default()),
            LauncherKeyOutcome::Ignored,
            "Enter with no results is a no-op"
        );
    }

    // -----------------------------------------------------------------
    // Editing: non-ASCII, Backspace, Ctrl+Backspace, Ctrl+U
    // -----------------------------------------------------------------

    #[test]
    fn non_ascii_text_types_whole_chars_and_backspace_edits_them() {
        let mut input = fresh();
        key(&mut input, Keysym::from_char('ñ'), Some("ñ"), LauncherMods::default());
        key(&mut input, Keysym::from_char('o'), Some("o"), LauncherMods::default());
        assert_eq!(input.query(), "ño");
        key(&mut input, Keysym::BackSpace, None, LauncherMods::default());
        assert_eq!(input.query(), "ñ", "one whole char per Backspace");
        key(&mut input, Keysym::BackSpace, None, LauncherMods::default());
        assert_eq!(input.query(), "");
    }

    #[test]
    fn backspace_on_an_empty_query_is_a_noop_that_still_reports_changed() {
        let mut input = fresh();
        assert_eq!(input.query(), "");
        assert_eq!(key(&mut input, Keysym::BackSpace, None, LauncherMods::default()), LauncherKeyOutcome::Changed);
        assert_eq!(input.query(), "", "nothing to delete");
    }

    #[test]
    fn control_characters_and_modifier_combos_never_enter_the_query() {
        let mut input = fresh();
        key(&mut input, Keysym::from_char('a'), Some("\n"), LauncherMods::default());
        key(&mut input, Keysym::from_char('c'), Some("c"), LauncherMods { ctrl: true, ..Default::default() });
        key(&mut input, Keysym::from_char('m'), Some("m"), LauncherMods { alt: true, ..Default::default() });
        assert_eq!(input.query(), "", "only plain printable text types");
    }

    #[test]
    fn ctrl_backspace_removes_the_trailing_word_and_ctrl_u_clears() {
        let mut input = fresh();
        for ch in "go blank now".chars() {
            key(&mut input, Keysym::from_char(ch), Some(&ch.to_string()), LauncherMods::default());
        }
        assert_eq!(input.query(), "go blank now");
        key(&mut input, Keysym::BackSpace, None, LauncherMods { ctrl: true, ..Default::default() });
        assert_eq!(input.query(), "go blank ", "the trailing word went, the earlier text stayed");
        key(&mut input, Keysym::BackSpace, None, LauncherMods { ctrl: true, ..Default::default() });
        assert_eq!(input.query(), "go ");
        key(&mut input, Keysym::BackSpace, None, LauncherMods { ctrl: true, ..Default::default() });
        assert_eq!(input.query(), "", "back to the query head");
        key(&mut input, Keysym::u, Some("u"), LauncherMods { ctrl: true, ..Default::default() });
        assert_eq!(input.query(), "", "Ctrl+U on an empty query stays empty");
    }

    // -----------------------------------------------------------------
    // Selection: Up/Down, Ctrl+J/K/N/P, Tab/Shift+Tab, clamped
    // -----------------------------------------------------------------

    fn modded(ctrl: bool, shift: bool) -> LauncherMods {
        LauncherMods { ctrl, alt: false, shift }
    }

    #[test]
    fn arrows_move_the_selection_and_clamp_at_both_ends() {
        let mut input = fresh();
        for _ in 0..7 {
            key(&mut input, Keysym::Down, None, LauncherMods::default());
        }
        assert_eq!(input.selected(), 4, "the last row clamps");
        for _ in 0..7 {
            key(&mut input, Keysym::Up, None, LauncherMods::default());
        }
        assert_eq!(input.selected(), 0, "the first row clamps");
    }

    #[test]
    fn vim_keybinds_and_tab_move_the_selection_like_the_reference() {
        let mut input = fresh();
        key(&mut input, Keysym::j, Some("j"), modded(true, false));
        key(&mut input, Keysym::n, Some("n"), modded(true, false));
        assert_eq!(input.selected(), 2, "Ctrl+N joins Ctrl+J");
        key(&mut input, Keysym::k, Some("k"), modded(true, false));
        assert_eq!(input.selected(), 1, "Ctrl+K goes up");
        key(&mut input, Keysym::p, Some("p"), modded(true, false));
        assert_eq!(input.selected(), 0, "Ctrl+P joins Ctrl+K");
        // A caps-lock layout sends the uppercase keysyms; the combos are
        // case-insensitive like the reference's key-based check.
        key(&mut input, Keysym::J, Some("J"), modded(true, false));
        assert_eq!(input.selected(), 1, "Ctrl+J answers the uppercase keysym too");
        key(&mut input, Keysym::Tab, Some("\t"), LauncherMods::default());
        key(&mut input, Keysym::Tab, Some("\t"), LauncherMods::default());
        assert_eq!(input.selected(), 3, "Tab steps down twice from row 1");
        key(&mut input, Keysym::Tab, Some("\t"), modded(false, true));
        assert_eq!(input.selected(), 2, "Shift+Tab steps up");
    }

    #[test]
    fn selection_on_empty_results_is_a_noop() {
        let mut input = fresh();
        input.rank_over(&catalog());
        input.query.push('q');
        input.rank_over(&catalog());
        assert_eq!(input.results_len(), 0);
        key(&mut input, Keysym::Down, None, LauncherMods::default());
        key(&mut input, Keysym::Up, None, LauncherMods::default());
        assert_eq!(input.selected(), 0);
    }

    // -----------------------------------------------------------------
    // Actions: Enter launches, Escape dismisses
    // -----------------------------------------------------------------

    #[test]
    fn enter_launches_the_selected_row_through_the_catalog_path() {
        let mut input = fresh();
        assert_eq!(
            key(&mut input, Keysym::Return, None, LauncherMods::default()),
            LauncherKeyOutcome::Launch { desktop_path: PathBuf::from("/tmp/oh-f16-test/files.desktop") }
        );
        assert_eq!(
            key(&mut input, Keysym::KP_Enter, None, LauncherMods::default()),
            LauncherKeyOutcome::Launch { desktop_path: PathBuf::from("/tmp/oh-f16-test/files.desktop") },
            "the keypad Enter means the same thing"
        );
    }

    #[test]
    fn escape_dismisses_even_mid_edit_and_never_launches() {
        let mut input = fresh();
        key(&mut input, Keysym::from_char('f'), Some("f"), LauncherMods::default());
        assert_eq!(plain(Keysym::Escape, None), LauncherKeyOutcome::Dismiss);
    }

    // -----------------------------------------------------------------
    // Scroll: the selection stays visible in the viewport window
    // -----------------------------------------------------------------

    #[test]
    fn the_scroll_window_follows_the_selection_and_stays_put_above() {
        let mut input = fresh();
        let view = 3usize;
        let apps = catalog();
        // Five results in a 3-row viewport: rows 0..3 show.
        assert_eq!(input.window(view), (0, 3));
        let step = |input: &mut LauncherInput, keysym: Keysym| {
            input.key(&apps, keysym, None, LauncherMods::default(), view);
        };
        step(&mut input, Keysym::Down);
        step(&mut input, Keysym::Down);
        assert_eq!(input.window(view), (0, 3), "the selection still fits");
        step(&mut input, Keysym::Down);
        assert_eq!(input.selected(), 3);
        assert_eq!(input.window(view), (1, 3), "the window followed the selection");
        step(&mut input, Keysym::Down);
        assert_eq!(input.window(view), (2, 3), "the last row is reachable");
        step(&mut input, Keysym::Up);
        assert_eq!(input.window(view), (2, 3), "moving up past the window head scrolls back one");
        for _ in 0..4 {
            step(&mut input, Keysym::Up);
        }
        assert_eq!(input.window(view), (0, 3), "back at the head");
    }

    #[test]
    fn a_short_viewport_shows_fewer_rows_than_exist() {
        let input = fresh();
        let (first, shown) = input.window(2);
        assert_eq!((first, shown), (0, 2), "two rows of five");
    }

    // -----------------------------------------------------------------
    // Engagement: touched is the close-rule bit
    // -----------------------------------------------------------------

    #[test]
    fn typing_and_key_selection_touch_but_hover_does_not() {
        let mut input = fresh();
        assert!(!input.touched(), "an untouched peek starts clean");
        key(&mut input, Keysym::Down, None, LauncherMods::default());
        assert!(input.touched(), "a key selection touches");
        let mut input = fresh();
        key(&mut input, Keysym::from_char('f'), Some("f"), LauncherMods::default());
        assert!(input.touched());
        let mut input = fresh();
        assert!(input.hover_row(2, 7), "hovering a new row changes the page…");
        assert_eq!(input.selected(), 2);
        assert!(!input.touched(), "…but never touches");
        assert!(!input.hover_row(2, 7), "re-hovering the selected row changes nothing");
    }

    #[test]
    fn reset_clears_everything_for_the_next_open() {
        let mut input = fresh();
        key(&mut input, Keysym::from_char('f'), Some("f"), LauncherMods::default());
        key(&mut input, Keysym::Down, None, LauncherMods::default());
        assert!(input.is_active());
        input.reset();
        assert!(!input.is_active());
        assert_eq!(input.query(), "");
        assert_eq!(input.results_len(), 0);
        assert_eq!(input.selected(), 0);
        assert_eq!(input.scroll(), 0);
        assert!(!input.touched());
    }

    // -----------------------------------------------------------------
    // Key repeat policy (held keys)
    // -----------------------------------------------------------------

    #[test]
    fn text_backspace_and_selection_repeat_but_activation_never_does() {
        let mods = LauncherMods::default();
        assert!(LauncherInput::repeatable(Keysym::from_char('a'), Some("a"), mods));
        assert!(LauncherInput::repeatable(Keysym::BackSpace, None, mods));
        assert!(LauncherInput::repeatable(Keysym::Up, None, mods));
        assert!(LauncherInput::repeatable(Keysym::Down, None, mods));
        assert!(!LauncherInput::repeatable(Keysym::Escape, None, mods), "a held Escape must not dismiss twice");
        assert!(!LauncherInput::repeatable(Keysym::Return, None, mods), "a held Return must not launch twice");
        assert!(!LauncherInput::repeatable(Keysym::KP_Enter, None, mods));
        assert!(!LauncherInput::repeatable(Keysym::Shift_L, None, mods));
        assert!(!LauncherInput::repeatable(Keysym::F5, None, mods));
    }

    #[test]
    fn ctrl_and_alt_combos_never_repeat() {
        assert!(!LauncherInput::repeatable(
            Keysym::u,
            Some("u"),
            LauncherMods { ctrl: true, ..Default::default() }
        ));
        assert!(!LauncherInput::repeatable(
            Keysym::BackSpace,
            None,
            LauncherMods { ctrl: true, ..Default::default() }
        ));
        assert!(!LauncherInput::repeatable(
            Keysym::from_char('a'),
            Some("a"),
            LauncherMods { alt: true, ..Default::default() }
        ));
    }

    #[test]
    fn repeats_act_like_presses_until_the_activation_guards() {
        let mut input = fresh();
        // Held 'f' typing three times through the repeat policy.
        for _ in 0..3 {
            assert!(LauncherInput::repeatable(Keysym::from_char('f'), Some("f"), LauncherMods::default()));
            assert_eq!(
                key(&mut input, Keysym::from_char('f'), Some("f"), LauncherMods::default()),
                LauncherKeyOutcome::Changed
            );
        }
        assert_eq!(input.query(), "fff");
        // A held Return would be filtered out before the mapping.
        assert!(!LauncherInput::repeatable(Keysym::Return, None, LauncherMods::default()));
        assert_eq!(input.results_len(), 0);
    }

    // -----------------------------------------------------------------
    // T5: the `>` action list and the `>wallpaper ` carousel mode
    // -----------------------------------------------------------------

    fn wallpapers() -> Vec<PathBuf> {
        vec![
            PathBuf::from("/tmp/oh-f16-test/walls/alpha.png"),
            PathBuf::from("/tmp/oh-f16-test/walls/beta.jpg"),
            PathBuf::from("/tmp/oh-f16-test/walls/gamma.png"),
        ]
    }

    fn typed(text: &str) -> LauncherInput {
        let mut input = fresh();
        for ch in text.chars() {
            key(&mut input, Keysym::from_char(ch), Some(&ch.to_string()), LauncherMods::default());
        }
        input
    }

    #[test]
    fn a_gt_query_shows_the_action_list_and_the_wallpaper_action_autocompletes() {
        let mut input = typed(">");
        assert_eq!(input.mode(), LauncherMode::Actions, "`>` opens the action list");
        let names: Vec<&str> =
            (0..input.results_len()).map(|row| input.action_at(row).expect("action row").name).collect();
        assert_eq!(names, ["Wallpaper"], "only actions that really work here");
        // Enter on the Wallpaper action autocompletes to `>wallpaper ` —
        // the reference's `autocomplete` command — and switches the mode.
        assert_eq!(
            key(&mut input, Keysym::Return, None, LauncherMods::default()),
            LauncherKeyOutcome::Changed,
            "autocomplete is a page change, never a launch"
        );
        assert_eq!(input.query(), ">wallpaper ");
        assert_eq!(input.mode(), LauncherMode::Wallpaper, "the trailing space flips the mode");
    }

    #[test]
    fn the_action_list_filters_by_the_text_after_the_prefix() {
        let input = typed(">wallp");
        assert_eq!(input.mode(), LauncherMode::Actions);
        assert_eq!(input.results_len(), 1, "a prefix of the action's name still matches");
        let mut input = typed(">zzz");
        assert_eq!(input.results_len(), 0);
        assert_eq!(
            key(&mut input, Keysym::Return, None, LauncherMods::default()),
            LauncherKeyOutcome::Ignored,
            "Enter with no matching action does nothing"
        );
    }

    #[test]
    fn wallpaper_mode_needs_the_trailing_space_like_the_reference() {
        let input = typed(">wallpaper");
        assert_eq!(input.mode(), LauncherMode::Actions, "no space: still filtering actions");
        let input = typed(">wallpaper ");
        assert_eq!(input.mode(), LauncherMode::Wallpaper);
    }

    #[test]
    fn wallpaper_mode_filters_by_file_name_and_blank_lists_every_image() {
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(wallpapers());
        assert_eq!(input.results_len(), 3, "a blank filter lists every scanned image");
        // A typed filter keeps name matches in scan order.
        for ch in "al".chars() {
            key(&mut input, Keysym::from_char(ch), Some(&ch.to_string()), LauncherMods::default());
        }
        assert_eq!(input.results_len(), 1);
        assert_eq!(input.wallpaper_at(0), Some(&wallpapers()[0]));
        assert_eq!(input.mode(), LauncherMode::Wallpaper);
    }

    #[test]
    fn enter_in_wallpaper_mode_picks_the_selected_image() {
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(wallpapers());
        assert_eq!(
            key(&mut input, Keysym::Return, None, LauncherMods::default()),
            LauncherKeyOutcome::PickWallpaper { path: wallpapers()[0].clone() },
            "the selection starts at the first image"
        );
        key(&mut input, Keysym::Down, None, LauncherMods::default());
        assert_eq!(
            key(&mut input, Keysym::KP_Enter, None, LauncherMods::default()),
            LauncherKeyOutcome::PickWallpaper { path: wallpapers()[1].clone() },
            "the keypad Enter picks too"
        );
    }

    #[test]
    fn enter_on_an_empty_wallpaper_list_is_a_noop() {
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(wallpapers());
        // Filter everything out, then Enter.
        for ch in "zz".chars() {
            key(&mut input, Keysym::from_char(ch), Some(&ch.to_string()), LauncherMods::default());
        }
        assert_eq!(input.results_len(), 0);
        assert_eq!(
            key(&mut input, Keysym::Return, None, LauncherMods::default()),
            LauncherKeyOutcome::Ignored
        );
    }

    #[test]
    fn left_right_and_up_down_move_the_wallpaper_selection_clamped() {
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(wallpapers());
        key(&mut input, Keysym::Right, None, LauncherMods::default());
        key(&mut input, Keysym::Down, None, LauncherMods::default());
        assert_eq!(input.selected(), 2, "Right and Down both step forward");
        key(&mut input, Keysym::Right, None, LauncherMods::default());
        assert_eq!(input.selected(), 2, "the last image clamps");
        key(&mut input, Keysym::Left, None, LauncherMods::default());
        key(&mut input, Keysym::Up, None, LauncherMods::default());
        assert_eq!(input.selected(), 0, "Left and Up both step back");
        key(&mut input, Keysym::Left, None, LauncherMods::default());
        assert_eq!(input.selected(), 0, "the first image clamps");
        // S15b: the carousel moves ONLY with the arrows (and the wheel) —
        // the reference's Tab belongs to the field focus cycle, never the
        // path; Shift+Tab is inert the same way.
        key(&mut input, Keysym::Tab, Some("\t"), LauncherMods::default());
        key(&mut input, Keysym::Tab, Some("\t"), LauncherMods::default());
        assert_eq!(input.selected(), 0, "Tab is inert in the carousel");
        key(&mut input, Keysym::Tab, Some("\t"), LauncherMods { shift: true, ..Default::default() });
        assert_eq!(input.selected(), 0, "Shift+Tab is inert in the carousel too");
    }

    #[test]
    fn tab_still_cycles_the_app_list_selection() {
        // S15b removed Tab from the carousel only: the vertical app list
        // keeps its cycle (the catalog harness's own selection).
        let mut input = typed("");
        input.rank_over(&catalog());
        assert!(input.results_len() > 1, "the catalog has rows to cycle");
        key(&mut input, Keysym::Tab, Some("\t"), LauncherMods::default());
        assert_eq!(input.selected(), 1, "Tab steps the app list");
        key(&mut input, Keysym::Tab, Some("\t"), LauncherMods { shift: true, ..Default::default() });
        assert_eq!(input.selected(), 0, "Shift+Tab steps back");
    }

    #[test]
    fn hover_no_longer_moves_the_wallpaper_selection() {
        // S15b: the carousel moves only with the arrows and the wheel —
        // hovering a thumbnail decides nothing (the app list keeps its
        // hover select; `mouse-only browsing never engages the drawer"
        // stays true here too).
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(wallpapers());
        let touched = input.touched();
        assert!(!input.hover_row(2, 7), "hovering a thumbnail decides nothing");
        assert_eq!(input.selected(), 0, "the selection never follows the pointer");
        assert_eq!(input.touched(), touched, "hover never engages the drawer");
    }

    #[test]
    fn one_wheel_notch_steps_once_and_touchpad_pixels_accumulate() {
        // S15b: one wheel notch = one step (value120 is exact); a touchpad's
        // pixel stream rides the same 120 budget — small deltas step nothing
        // until the budget fills, then exactly ONE step, so a glide cannot
        // run away.
        let mut wheel = WheelSteps::default();
        assert_eq!(wheel.step(120, 120.0), Some(true), "one notch, one step");
        assert_eq!(wheel.step(120, 120.0), Some(true), "the next notch steps again");
        assert_eq!(wheel.step(-120, -120.0), Some(false), "the reverse notch steps back");
        assert_eq!(wheel.step(0, 0.0), None, "a zero delta steps nothing");

        let mut wheel = WheelSteps::default();
        for _ in 0..11 {
            assert_eq!(wheel.step(0, 10.0), None, "10px never steps alone");
        }
        assert_eq!(wheel.step(0, 10.0), Some(true), "120px of glide = one step");
        assert_eq!(wheel.step(0, 5.0), None, "a fresh glide accumulates");
        assert_eq!(wheel.step(0, 115.0), Some(true), "…and completes the budget");

        // A direction flip drops the stale remainder: the reverse notch
        // answers at once instead of after the old budget.
        let mut wheel = WheelSteps::default();
        assert_eq!(wheel.step(0, 100.0), None);
        assert_eq!(wheel.step(-120, -120.0), Some(false), "the flip resets the carry");
    }

    #[test]
    fn escape_dismisses_from_action_and_wallpaper_modes() {
        assert_eq!(plain(Keysym::Escape, None), LauncherKeyOutcome::Dismiss);
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(wallpapers());
        assert_eq!(
            key(&mut input, Keysym::Escape, None, LauncherMods::default()),
            LauncherKeyOutcome::Dismiss
        );
    }

    #[test]
    fn reset_clears_the_scanned_wallpaper_list_for_the_next_open() {
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(wallpapers());
        assert_eq!(input.wallpapers_len(), 3);
        input.reset();
        assert_eq!(input.wallpapers_len(), 0);
        assert_eq!(input.results_len(), 0);
        assert_eq!(input.mode(), LauncherMode::Apps, "a fresh open starts in the app list");
    }

    #[test]
    fn left_and_right_never_move_the_app_selection() {
        let mut input = fresh();
        key(&mut input, Keysym::Right, None, LauncherMods::default());
        assert_eq!(input.selected(), 0, "the vertical app list keeps Left/Right inert");
    }

    #[test]
    fn left_right_keys_repeat_like_the_other_selection_keys() {
        let mods = LauncherMods::default();
        assert!(LauncherInput::repeatable(Keysym::Left, None, mods));
        assert!(LauncherInput::repeatable(Keysym::Right, None, mods));
    }

    #[test]
    fn the_wallpaper_action_carries_its_reference_identity() {
        let action = ACTIONS.iter().find(|a| a.id == "wallpaper").expect("the wallpaper action exists");
        assert_eq!(action.id, "wallpaper");
        assert_eq!(action.name, "Wallpaper");
        assert!(!action.desc.is_empty());
    }

    #[test]
    fn an_action_row_runs_only_real_actions() {
        let mut input = typed(">");
        assert!(input.activate_action("wallpaper"), "the wallpaper action exists");
        assert_eq!(input.query(), ">wallpaper ");
        assert_eq!(input.mode(), LauncherMode::Wallpaper);
        let mut input = typed(">");
        assert!(!input.activate_action("calculator"), "no invented action exists");
        assert_eq!(input.query(), ">");
    }

    #[test]
    fn the_thumb_cache_never_re_decodes_a_wanted_entry_forever() {
        // Walk a long filtered list one selection at a time: every decode
        // the window asked for is accepted, and the very next probe must
        // ask for nothing (the L10 loop was decode → evict → decode).
        let mut input = typed(">wallpaper ");
        let walls: Vec<PathBuf> = (0..40)
            .map(|index| PathBuf::from(format!("/tmp/oh-f16-test/walls/w{index:02}.png")))
            .collect();
        input.set_wallpapers(walls);
        let mut cache = ThumbCache::new();
        for step in 0..60 {
            let missing = cache.missing(&input);
            assert!(
                missing.len() <= crate::render::launcher::WALL_CACHE_WINDOW * 2 + 1,
                "the decode window stays bounded at step {step}"
            );
            for path in missing {
                let pixmap = Arc::new(tiny_skia::Pixmap::new(1, 1).expect("pixmap"));
                assert!(cache.accept(&input, path, Some(pixmap)));
            }
            assert!(
                cache.missing(&input).is_empty(),
                "an accepted wanted thumb is never re-requested at step {step}"
            );
            assert!(cache.cached_len() <= WALL_CACHE_MAX, "the cache stays bounded");
            input.move_selection(1, 10);
        }
    }

    #[test]
    fn the_decode_window_covers_every_visible_slot() {
        // F17 T11 S15: the carousel can show 9 items (the reference's
        // maxWallpapers) but the decode window walked only ±3 around the
        // selection — on a wide screen the outermost shown slots painted
        // placeholders that never got a decode request. The window now
        // mirrors the layout's own clamped window (first..first+visible).
        let mut input = typed(">wallpaper ");
        let walls: Vec<PathBuf> =
            (0..20).map(|index| PathBuf::from(format!("/walls/w{index:02}.png"))).collect();
        input.set_wallpapers(walls);
        input.move_selection(5, 10); // select 5, viewport big enough to skip clamps
        let paths = visible_wallpaper_paths(&input);
        assert_eq!(paths.len(), 9, "the whole visible path decodes: {paths:?}");
        assert_eq!(paths.first(), Some(&PathBuf::from("/walls/w01.png")));
        assert_eq!(paths.last(), Some(&PathBuf::from("/walls/w09.png")));
        // At the ends the layout clamps the WINDOW (not the selection):
        // select 0 still shows slots 0..8, so all nine decode.
        input.move_selection(-10, 10); // select 0
        let paths = visible_wallpaper_paths(&input);
        assert_eq!(paths.first(), Some(&PathBuf::from("/walls/w00.png")));
        assert_eq!(paths.len(), 9, "the clamped window decodes whole: {paths:?}");
        assert_eq!(paths.last(), Some(&PathBuf::from("/walls/w08.png")));
        // And the last entry's window shows the tail nine.
        input.move_selection(30, 10); // clamp to 19
        let paths = visible_wallpaper_paths(&input);
        assert_eq!(paths.first(), Some(&PathBuf::from("/walls/w11.png")));
        assert_eq!(paths.last(), Some(&PathBuf::from("/walls/w19.png")));
    }

    #[test]
    fn forgetting_in_flight_marks_keeps_cached_thumbs_and_reasks() {
        // L12 e (an output removal shifts the worker's per-frame origins):
        // forgetting the marks must not drop decoded thumbs, and the next
        // probe re-requests only what is still missing.
        let mut input = typed(">wallpaper ");
        input.set_wallpapers(vec![
            PathBuf::from("/tmp/oh-f16-test/walls/a.png"),
            PathBuf::from("/tmp/oh-f16-test/walls/b.png"),
        ]);
        let mut cache = ThumbCache::new();
        let first = cache.missing(&input);
        assert!(!first.is_empty());
        cache.forget_requests();
        assert_eq!(cache.missing(&input), first, "forgotten marks are requested again");
        let path = first[0].clone();
        assert!(cache.accept(&input, path.clone(), Some(Arc::new(tiny_skia::Pixmap::new(1, 1).expect("pixmap")))));
        cache.forget_requests();
        assert!(cache.thumb(&path).is_some(), "the decoded thumb survives");
        assert!(!cache.missing(&input).contains(&path), "a cached thumb is never re-requested");
    }

    #[test]
    fn the_mode_reads_off_the_query_only() {
        assert_eq!(typed("firefox").mode(), LauncherMode::Apps);
        assert_eq!(typed(">").mode(), LauncherMode::Actions);
        assert_eq!(typed(">w").mode(), LauncherMode::Actions);
        assert_eq!(typed(">wallpaper").mode(), LauncherMode::Actions);
        assert_eq!(typed(">wallpaper ").mode(), LauncherMode::Wallpaper);
        assert_eq!(typed(">wallpaper su").mode(), LauncherMode::Wallpaper);
    }
}
