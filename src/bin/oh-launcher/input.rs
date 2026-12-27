//! oh-launcher keyboard input (F12 T4, S1–S2).
//!
//! Pure key→state mapping for the launcher: one key press against the
//! [`LauncherView`] yields one [`Action`]. No Wayland, no process state, so
//! every behavior below is pinned by the unit tests in this file. The
//! window (T4 `window.rs`) forwards `press_key`/`repeat_key` events here
//! and executes the returned action.
//!
//! Safety contract:
//! - Editing always keeps the caret on a UTF-8 char boundary; a caret that
//!   is somehow off-boundary is floored, never panics.
//! - Backspace/Delete remove exactly one full `char`, so multibyte input
//!   (accents, CJK) edits whole glyphs.
//! - Typed text carrying control characters, or text typed with Ctrl/Alt
//!   held, never enters the query (combos are shortcuts, not text).
//! - Enter launches only when a result is actually selected; with no
//!   results it is a no-op, Escape always dismisses.

use smithay_client_toolkit::seat::keyboard::Keysym;

use crate::view::LauncherView;

/// What one key press asks the window to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// State changed (or nothing); keep the window open.
    None,
    /// Close the launcher without launching (Escape, focus loss).
    Dismiss,
    /// Launch `view.selected_entry()` now.
    Launch,
}

/// Modifier state mirrored from `KeyboardHandler::update_modifiers`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
}

/// Applies one key press to the view and reports what the window should do.
pub fn handle_key(
    view: &mut LauncherView,
    keysym: Keysym,
    utf8: Option<&str>,
    mods: Modifiers,
) -> Action {
    // Escape first: dismiss wins over every other meaning, even mid-edit.
    if keysym == Keysym::Escape {
        return Action::Dismiss;
    }
    if keysym == Keysym::Return || keysym == Keysym::KP_Enter {
        return if view.selected_entry().is_some() {
            Action::Launch
        } else {
            Action::None
        };
    }
    match keysym {
        Keysym::BackSpace => {
            backspace(view);
            view.clear_error();
        }
        Keysym::Delete => {
            delete_at_caret(view);
            view.clear_error();
        }
        Keysym::Left => {
            view.set_caret(view.caret().saturating_sub(1));
            view.clear_error();
        }
        Keysym::Right => {
            view.set_caret(view.caret() + 1);
            view.clear_error();
        }
        Keysym::Home => {
            view.set_caret(0);
            view.clear_error();
        }
        Keysym::End => {
            view.set_caret(view.query().len());
            view.clear_error();
        }
        Keysym::Up => {
            view.move_selection(-1);
            view.clear_error();
        }
        Keysym::Down => {
            view.move_selection(1);
            view.clear_error();
        }
        _ => {
            // Modifier combos are shortcuts, never text; control characters
            // are not displayable query content either.
            if mods.ctrl || mods.alt {
                return Action::None;
            }
            let Some(text) = utf8 else {
                return Action::None;
            };
            if text.is_empty() || text.chars().any(char::is_control) {
                return Action::None;
            }
            insert_at_caret(view, text);
            view.clear_error();
        }
    }
    Action::None
}

/// Whether one synthesized repeat of this (already-held) key may run
/// through the normal mapping. Deletion, navigation and text keys repeat;
/// activation/dismiss (Return, KP_Enter, Escape) must never fire twice — a
/// held key may launch one app and dismiss once, not many — and keys the
/// launcher cannot act on (modifiers, function keys, dead keys, control
/// characters) have nothing to repeat.
pub fn repeatable(keysym: Keysym, utf8: Option<&str>) -> bool {
    if matches!(keysym, Keysym::Escape | Keysym::Return | Keysym::KP_Enter) {
        return false;
    }
    match keysym {
        Keysym::BackSpace
        | Keysym::Delete
        | Keysym::Left
        | Keysym::Right
        | Keysym::Home
        | Keysym::End
        | Keysym::Up
        | Keysym::Down => true,
        _ => utf8.is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control)),
    }
}

/// Applies one synthesized repeat of an already-held key. Returns `None`
/// when the repeat is blocked — activation/dismiss keys (no double
/// launch/dismiss), modifier combos (shortcuts, not repeated text), and
/// keys with no repeating effect — meaning the caller must neither execute
/// an action nor repaint. `Some(action)` mirrors [`handle_key`].
pub fn handle_repeat(
    view: &mut LauncherView,
    keysym: Keysym,
    utf8: Option<&str>,
    mods: Modifiers,
) -> Option<Action> {
    if !repeatable(keysym, utf8) {
        return None;
    }
    if mods.ctrl || mods.alt {
        return None;
    }
    Some(handle_key(view, keysym, utf8, mods))
}

/// Splices `text` in at the caret and parks the caret after it.
fn insert_at_caret(view: &mut LauncherView, text: &str) {
    let caret = view.caret();
    let mut query = view.query().to_string();
    if !query.is_char_boundary(caret) {
        // Defensive: `set_caret` keeps the caret on boundaries, so this
        // cannot trigger — but insertion must never panic on hostile state.
        view.set_caret(caret);
        return;
    }
    query.insert_str(caret, text);
    view.set_query(&query);
    view.set_caret(caret + text.len());
}

/// Removes the one `char` before the caret (no-op at the start).
fn backspace(view: &mut LauncherView) {
    let caret = view.caret();
    let mut query = view.query().to_string();
    if caret > query.len() {
        // Defensive: a caret past the end snaps back instead of panicking.
        view.set_caret(query.len());
        return;
    }
    let mut start = caret.saturating_sub(1);
    while start > 0 && !query.is_char_boundary(start) {
        start -= 1;
    }
    if start == caret {
        return;
    }
    query.replace_range(start..caret, "");
    view.set_query(&query);
    view.set_caret(start);
}

/// Removes the one `char` under the caret (no-op at the end).
fn delete_at_caret(view: &mut LauncherView) {
    let caret = view.caret();
    let mut query = view.query().to_string();
    if caret >= query.len() {
        return;
    }
    let mut end = (caret + 1).min(query.len());
    while end < query.len() && !query.is_char_boundary(end) {
        end += 1;
    }
    query.replace_range(caret..end, "");
    view.set_query(&query);
    view.set_caret(caret);
}

#[cfg(test)]
mod tests {
    use super::{handle_key, handle_repeat, repeatable, Action, Modifiers};
    use crate::catalog::{AppEntry, Catalog};
    use crate::view::LauncherView;
    use smithay_client_toolkit::seat::keyboard::Keysym;
    use std::path::PathBuf;

    fn entry(id: &str, name: &str) -> AppEntry {
        AppEntry {
            id: id.to_string(),
            name: name.to_string(),
            icon: String::new(),
            desktop_path: PathBuf::from(format!("/tmp/oh-launcher-test/{id}.desktop")),
            generic: None,
            keywords: Vec::new(),
        }
    }

    fn view(entries: &[AppEntry]) -> LauncherView {
        let mut view = LauncherView::new(1.0);
        view.set_catalog(Catalog {
            entries: entries.to_vec(),
        });
        view
    }

    fn press(view: &mut LauncherView, keysym: Keysym, utf8: Option<&str>, ctrl: bool) -> Action {
        handle_key(view, keysym, utf8, Modifiers { ctrl, alt: false })
    }

    fn repeat(view: &mut LauncherView, keysym: Keysym, utf8: Option<&str>) -> Option<Action> {
        handle_repeat(view, keysym, utf8, Modifiers::default())
    }

    // -- Key repeat policy -------------------------------------------------

    #[test]
    fn repeat_of_printable_chars_inserts_each_one() {
        let mut view = view(&[]);
        for _ in 0..3 {
            assert_eq!(
                repeat(&mut view, Keysym::from_char('a'), Some("a")),
                Some(Action::None)
            );
        }
        assert_eq!(view.query(), "aaa");
        assert_eq!(view.caret(), 3);
    }

    #[test]
    fn repeat_of_backspace_and_delete_edits_the_query() {
        let mut view = view(&[]);
        for ch in ['a', 'b', 'c'] {
            press(&mut view, Keysym::from_char(ch), Some(&ch.to_string()), false);
        }
        assert_eq!(view.query(), "abc");
        assert_eq!(repeat(&mut view, Keysym::BackSpace, None), Some(Action::None));
        assert_eq!(view.query(), "ab");
        assert_eq!(repeat(&mut view, Keysym::Delete, None), Some(Action::None));
        assert_eq!(view.query(), "ab", "delete at the end edits nothing");
        assert_eq!(repeat(&mut view, Keysym::Home, None), Some(Action::None));
        assert_eq!(repeat(&mut view, Keysym::Delete, None), Some(Action::None));
        assert_eq!(view.query(), "b");
    }

    #[test]
    fn repeats_of_navigation_move_caret_and_selection() {
        let mut view = view(&[entry("a", "Alpha"), entry("b", "Beta"), entry("c", "Gamma")]);
        press(&mut view, Keysym::from_char('a'), Some("a"), false); // matches all 3
        for _ in 0..2 {
            assert_eq!(repeat(&mut view, Keysym::Down, None), Some(Action::None));
        }
        assert_eq!(view.selected(), 2);
        assert_eq!(repeat(&mut view, Keysym::Up, None), Some(Action::None));
        assert_eq!(view.selected(), 1);
        assert_eq!(repeat(&mut view, Keysym::Home, None), Some(Action::None));
        assert_eq!(view.caret(), 0);
        assert_eq!(repeat(&mut view, Keysym::Right, None), Some(Action::None));
        assert_eq!(view.caret(), 1, "right stops at the end of \"a\"");
        assert_eq!(repeat(&mut view, Keysym::End, None), Some(Action::None));
        assert_eq!(view.caret(), 1);
        assert_eq!(repeat(&mut view, Keysym::Left, None), Some(Action::None));
        assert_eq!(view.caret(), 0);
    }

    #[test]
    fn repeats_of_escape_return_and_kp_enter_are_blocked() {
        let mut view = view(&[entry("a", "Alpha")]);
        press(&mut view, Keysym::from_char('a'), Some("a"), false);
        assert_eq!(
            repeat(&mut view, Keysym::Return, None),
            None,
            "a held Return must not launch twice"
        );
        assert_eq!(repeat(&mut view, Keysym::KP_Enter, None), None);
        assert_eq!(
            repeat(&mut view, Keysym::Escape, None),
            None,
            "a held Escape must not dismiss"
        );
        assert_eq!(view.selected_entry().map(|e| e.name.as_str()), Some("Alpha"));
    }

    #[test]
    fn repeatable_table_pins_the_allowed_keysyms() {
        // Deletion, navigation and text keys repeat.
        assert!(repeatable(Keysym::BackSpace, None));
        assert!(repeatable(Keysym::Delete, None));
        assert!(repeatable(Keysym::Left, None));
        assert!(repeatable(Keysym::Right, None));
        assert!(repeatable(Keysym::Up, None));
        assert!(repeatable(Keysym::Down, None));
        assert!(repeatable(Keysym::Home, None));
        assert!(repeatable(Keysym::End, None));
        assert!(repeatable(Keysym::from_char('q'), Some("q")));
        // Activation/dismiss never repeats.
        assert!(!repeatable(Keysym::Escape, None));
        assert!(!repeatable(Keysym::Return, None));
        assert!(!repeatable(Keysym::KP_Enter, None));
        // Neither do keys the launcher cannot act on.
        assert!(!repeatable(Keysym::Shift_L, None));
        assert!(!repeatable(Keysym::Control_L, None));
        assert!(!repeatable(Keysym::Alt_L, None));
        assert!(!repeatable(Keysym::F5, None));
        assert!(!repeatable(Keysym::Tab, None));
        assert!(!repeatable(Keysym::from_char('x'), Some("\t")));
    }

    #[test]
    fn repeats_with_ctrl_or_alt_held_are_blocked() {
        let mut view = view(&[]);
        assert_eq!(
            handle_repeat(
                &mut view,
                Keysym::from_char('a'),
                Some("a"),
                Modifiers { ctrl: true, alt: false }
            ),
            None
        );
        assert_eq!(
            handle_repeat(
                &mut view,
                Keysym::from_char('a'),
                Some("a"),
                Modifiers { ctrl: false, alt: true }
            ),
            None
        );
        assert_eq!(view.query(), "");
    }

    // -- Text entry safety ------------------------------------------------

    #[test]
    fn typing_appends_utf8_and_parks_the_caret_after_it() {
        let mut view = view(&[]);
        assert_eq!(
            press(&mut view, Keysym::from_char('ñ'), Some("ñ"), false),
            Action::None
        );
        assert_eq!(
            press(&mut view, Keysym::from_char('o'), Some("o"), false),
            Action::None
        );
        assert_eq!(view.query(), "ño");
        assert_eq!(
            view.caret(),
            "ño".len(),
            "caret must sit on a char boundary"
        );
    }

    #[test]
    fn multibyte_typing_then_backspace_edits_whole_chars_only() {
        let mut view = view(&[]);
        for ch in ["añ", "日", "本"] {
            let first = ch.chars().next().unwrap();
            press(&mut view, Keysym::from_char(first), Some(ch), false);
        }
        assert_eq!(view.query(), "añ日本");
        // Three backspaces: 本, 日, ñ — one full char each, never a split byte.
        for expected in ["añ日", "añ", "a"] {
            press(&mut view, Keysym::BackSpace, None, false);
            assert_eq!(view.query(), expected);
        }
        press(&mut view, Keysym::BackSpace, None, false);
        assert_eq!(view.query(), "");
        assert_eq!(view.caret(), 0);
    }

    #[test]
    fn backspace_and_delete_on_empty_or_boundary_edges_are_noops() {
        let mut view = view(&[]);
        press(&mut view, Keysym::BackSpace, None, false);
        press(&mut view, Keysym::Delete, None, false);
        assert_eq!(view.query(), "");
        press(&mut view, Keysym::from_char('a'), Some("a"), false);
        // Delete at the end (caret after "a") is a no-op.
        press(&mut view, Keysym::Delete, None, false);
        assert_eq!(view.query(), "a");
        assert_eq!(view.caret(), 1);
    }

    #[test]
    fn insert_mid_query_keeps_both_sides() {
        let mut view = view(&[]);
        press(&mut view, Keysym::from_char('a'), Some("a"), false);
        press(&mut view, Keysym::from_char('b'), Some("b"), false);
        press(&mut view, Keysym::from_char('c'), Some("c"), false);
        press(&mut view, Keysym::Home, None, false);
        press(&mut view, Keysym::Right, None, false);
        press(&mut view, Keysym::from_char('X'), Some("X"), false);
        assert_eq!(view.query(), "aXbc");
        assert_eq!(view.caret(), "aX".len());
    }

    #[test]
    fn control_characters_and_modifier_combos_never_enter_the_query() {
        let mut view = view(&[]);
        press(&mut view, Keysym::from_char('a'), Some("\n"), false);
        press(&mut view, Keysym::from_char('c'), Some("c"), true);
        press(&mut view, Keysym::from_char('m'), Some("m"), false);
        assert_eq!(view.query(), "m", "only the plain key typed");
    }

    // -- Caret and selection bounds ---------------------------------------

    #[test]
    fn horizontal_arrows_and_home_end_clamp_to_the_query() {
        let mut view = view(&[]);
        press(&mut view, Keysym::from_char('a'), Some("a"), false);
        // Left already at 0 stays 0; Right past the end stays at the end.
        press(&mut view, Keysym::Home, None, false);
        press(&mut view, Keysym::Left, None, false);
        assert_eq!(view.caret(), 0);
        press(&mut view, Keysym::End, None, false);
        press(&mut view, Keysym::Right, None, false);
        assert_eq!(view.caret(), 1);
    }

    #[test]
    fn vertical_arrows_clamp_selection_at_both_ends() {
        let mut view = view(&[entry("a", "Alpha"), entry("b", "Beta"), entry("c", "Gamma")]);
        for _ in 0..5 {
            press(&mut view, Keysym::Down, None, false);
        }
        assert_eq!(view.selected(), 2, "selection must stop at the last row");
        for _ in 0..5 {
            press(&mut view, Keysym::Up, None, false);
        }
        assert_eq!(view.selected(), 0, "selection must stop at the first row");
        // No results: arrows must not panic.
        press(&mut view, Keysym::from_char('z'), Some("z"), false);
        press(&mut view, Keysym::Down, None, false);
        press(&mut view, Keysym::Up, None, false);
        assert_eq!(view.selected(), 0);
    }

    // -- Actions -----------------------------------------------------------

    #[test]
    fn enter_launches_the_selected_entry() {
        let mut view = view(&[entry("a", "Alpha")]);
        assert_eq!(
            press(&mut view, Keysym::Return, None, false),
            Action::Launch
        );
        assert_eq!(
            view.selected_entry().map(|e| e.name.as_str()),
            Some("Alpha")
        );
        // Keypad Enter means the same thing.
        assert_eq!(
            press(&mut view, Keysym::KP_Enter, None, false),
            Action::Launch
        );
    }

    #[test]
    fn enter_without_results_is_a_noop_and_escape_always_dismisses() {
        let mut view = view(&[entry("a", "Alpha")]);
        press(&mut view, Keysym::from_char('z'), Some("z"), false);
        assert_eq!(view.results_len(), 0);
        assert_eq!(press(&mut view, Keysym::Return, None, false), Action::None);
        assert_eq!(
            press(&mut view, Keysym::Escape, None, false),
            Action::Dismiss
        );
    }

    #[test]
    fn editing_clears_a_stale_error_banner() {
        let mut view = view(&[entry("a", "Alpha")]);
        view.set_error("gio launch failed".to_string());
        assert!(view.error().is_some());
        press(&mut view, Keysym::from_char('a'), Some("a"), false);
        assert!(view.error().is_none(), "typed text must clear the banner");
    }
}
