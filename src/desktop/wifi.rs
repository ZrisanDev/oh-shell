//! F18 T2 (S4): the Wi-Fi panel's password entry — the typed state and
//! the key policy for connecting to a NEW secured network.
//!
//! The security contract, pinned by tests:
//!
//! - **The password never renders**: the panel draws dots only
//!   ([`WifiEntry::mask`]), and the entry's `Debug` (an accidental log
//!   line, a panic message) masks the buffer — the secret exists only
//!   in the buffer until it moves into the D-Bus command body.
//! - **An empty buffer never submits** (NM would reject it; Enter on
//!   an empty field is inert).
//! - **Escape cancels** (drops the entry and the buffer with it — the
//!   caller closes the panel and restores the keyboard).
//! - The key policy mirrors the launcher's own rule: text and
//!   Backspace edit (and repeat), Escape/Enter never repeat, `Ctrl+U`
//!   clears, modifiers are shortcuts and never type text.

use smithay_client_toolkit::seat::keyboard::Keysym;

/// The modifier state for one key event (the launcher's `LauncherMods`
/// shape).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// One key press's outcome for the entry (the launcher outcome shape).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKeyOutcome {
    /// Nothing to do.
    Ignored,
    /// The buffer changed — repaint the mask.
    Changed,
    /// Submit the connection (the caller moves the buffer into the
    /// D-Bus command and drops the entry).
    Submit,
    /// Cancel: the entry and its buffer are dropped.
    Cancel,
}

/// One open password entry for one network (the list row's press
/// opened it; the shell owns the single live entry).
pub struct WifiEntry {
    /// The SSID's display string (the entry view's title).
    pub ssid: String,
    /// The SSID's raw bytes (the connect identity).
    pub ssid_bytes: Vec<u8>,
    /// The strongest AP's object path (the activate target).
    pub ap: String,
    /// The Wi-Fi device path.
    pub device: String,
    /// SAE (WPA3) picks the `sae` key management, else `wpa-psk`.
    pub sae: bool,
    /// The typed password. Never rendered, never logged, never
    /// persisted by the shell; dropped on submit/cancel.
    buffer: String,
}

impl std::fmt::Debug for WifiEntry {
    /// Masks the buffer: a Debug of the entry must never carry the
    /// secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WifiEntry")
            .field("ssid", &self.ssid)
            .field("ssid_bytes", &self.ssid_bytes.len())
            .field("ap", &self.ap)
            .field("device", &self.device)
            .field("sae", &self.sae)
            .field("buffer", &"<masked>")
            .finish()
    }
}

impl WifiEntry {
    /// Opens an entry for one network (the row press's shape).
    pub fn new(ssid: String, ssid_bytes: Vec<u8>, ap: String, device: String, sae: bool) -> Self {
        Self { ssid, ssid_bytes, ap, device, sae, buffer: String::new() }
    }

    /// The typed length (the mask's dot count).
    pub fn len(&self) -> usize {
        self.buffer.chars().count()
    }

    /// The masked rendering: one dot per typed char, capped — the
    /// password itself never renders, not even partially.
    pub fn mask(&self) -> String {
        mask_password(self.len())
    }

    /// The mask dots for `len` typed chars (capped at the field's
    /// drawn width's worth; the count still grows honestly via the
    /// same cap — dots beyond the cap are simply not drawn).
    pub fn mask_len(len: usize) -> usize {
        len.min(24)
    }

    /// Moves the password out for the D-Bus command (the only
    /// consumer) and leaves the entry empty — the caller drops it.
    pub fn take_password(&mut self) -> String {
        std::mem::take(&mut self.buffer)
    }

    /// Whether one synthesized repeat of this (already-held) key may
    /// run through the mapping — the launcher's own policy: text and
    /// Backspace repeat; Escape/Enter never; modifier shortcuts don't.
    pub fn repeatable(keysym: Keysym, utf8: Option<&str>, mods: WifiMods) -> bool {
        if matches!(keysym, Keysym::Escape | Keysym::Return | Keysym::KP_Enter) {
            return false;
        }
        if mods.ctrl || mods.alt {
            return false;
        }
        matches!(keysym, Keysym::BackSpace)
            || utf8.is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control))
    }

    /// One key press against the entry. Escape first (cancel wins over
    /// every other meaning, even mid-typing), then Enter (submit —
    /// only with content; NM rejects an empty PSK), then editing.
    pub fn key(&mut self, keysym: Keysym, utf8: Option<&str>, mods: WifiMods) -> EntryKeyOutcome {
        if keysym == Keysym::Escape {
            return EntryKeyOutcome::Cancel;
        }
        if keysym == Keysym::Return || keysym == Keysym::KP_Enter {
            return if self.buffer.is_empty() {
                EntryKeyOutcome::Ignored
            } else {
                EntryKeyOutcome::Submit
            };
        }
        match keysym {
            Keysym::BackSpace if !mods.alt => {
                if mods.ctrl {
                    self.buffer.clear();
                } else {
                    self.buffer.pop();
                }
                EntryKeyOutcome::Changed
            }
            Keysym::u | Keysym::U if mods.ctrl && !mods.alt => {
                self.buffer.clear();
                EntryKeyOutcome::Changed
            }
            _ => {
                // Modifier combos are shortcuts, never text; control
                // characters are not displayable content either.
                if mods.ctrl || mods.alt {
                    return EntryKeyOutcome::Ignored;
                }
                let Some(text) = utf8 else {
                    return EntryKeyOutcome::Ignored;
                };
                if text.is_empty() || text.chars().any(char::is_control) {
                    return EntryKeyOutcome::Ignored;
                }
                self.buffer.push_str(text);
                EntryKeyOutcome::Changed
            }
        }
    }
}

/// The dots one password field draws for `len` typed characters (the
/// pure half of [`WifiEntry::mask`], so render tests pin the masking).
pub fn mask_password(len: usize) -> String {
    "•".repeat(WifiEntry::mask_len(len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> WifiEntry {
        WifiEntry::new(
            "cafe".to_string(),
            b"cafe".to_vec(),
            "/org/freedesktop/NetworkManager/AccessPoints/5".to_string(),
            "/org/freedesktop/NetworkManager/Devices/3".to_string(),
            false,
        )
    }

    fn mods(ctrl: bool, alt: bool) -> WifiMods {
        WifiMods { ctrl, alt, shift: false }
    }

    #[test]
    fn the_password_never_renders_and_debug_never_carries_it() {
        let mut entry = entry();
        for ch in "s3cr3t-pass".chars() {
            assert_eq!(
                entry.key(Keysym::from_char(ch), Some(&ch.to_string()), mods(false, false)),
                EntryKeyOutcome::Changed
            );
        }
        assert_eq!(entry.len(), 11);
        let mask = entry.mask();
        assert!(mask.chars().all(|c| c == '•'), "dots only: {mask}");
        assert_eq!(mask.chars().count(), 11, "one dot per typed char");
        let text = format!("{entry:?}");
        assert!(!text.contains("s3cr3t-pass"), "the secret leaked into Debug: {text}");
        assert!(text.contains("<masked>"), "the mask marks the field: {text}");
        // The only consumer is the D-Bus command; taking empties.
        assert_eq!(entry.take_password(), "s3cr3t-pass");
        assert_eq!(entry.len(), 0);
    }

    #[test]
    fn empty_enter_is_inert_and_full_enter_submits() {
        let mut entry = entry();
        assert_eq!(entry.key(Keysym::Return, None, mods(false, false)), EntryKeyOutcome::Ignored);
        assert_eq!(entry.key(Keysym::a, Some("a"), mods(false, false)), EntryKeyOutcome::Changed);
        assert_eq!(entry.key(Keysym::KP_Enter, None, mods(false, false)), EntryKeyOutcome::Submit);
    }

    #[test]
    fn escape_cancels_over_every_other_meaning() {
        let mut entry = entry();
        entry.key(Keysym::a, Some("a"), mods(false, false));
        assert_eq!(entry.key(Keysym::Escape, None, mods(false, false)), EntryKeyOutcome::Cancel);
    }

    #[test]
    fn editing_rules_follow_the_launcher_shape() {
        let mut entry = entry();
        entry.key(Keysym::a, Some("a"), mods(false, false));
        entry.key(Keysym::b, Some("b"), mods(false, false));
        assert_eq!(entry.len(), 2);
        assert_eq!(entry.key(Keysym::BackSpace, None, mods(false, false)), EntryKeyOutcome::Changed);
        assert_eq!(entry.len(), 1);
        // Ctrl+Backspace clears the whole field; Ctrl+U too.
        entry.key(Keysym::c, Some("c"), mods(false, false));
        entry.key(Keysym::BackSpace, None, mods(true, false));
        assert_eq!(entry.len(), 0);
        entry.key(Keysym::d, Some("d"), mods(false, false));
        entry.key(Keysym::u, None, mods(true, false));
        assert_eq!(entry.len(), 0);
        // Modifier combos never type; control chars never type.
        assert_eq!(entry.key(Keysym::c, Some("c"), mods(true, false)), EntryKeyOutcome::Ignored);
        assert_eq!(entry.key(Keysym::Tab, Some("\t"), mods(false, false)), EntryKeyOutcome::Ignored);
        // Repeats: text and BackSpace repeat, Escape/Enter never.
        assert!(WifiEntry::repeatable(Keysym::a, Some("a"), mods(false, false)));
        assert!(WifiEntry::repeatable(Keysym::BackSpace, None, mods(false, false)));
        assert!(!WifiEntry::repeatable(Keysym::Escape, None, mods(false, false)));
        assert!(!WifiEntry::repeatable(Keysym::Return, None, mods(false, false)));
        assert!(!WifiEntry::repeatable(Keysym::BackSpace, None, mods(true, false)));
    }

    #[test]
    fn the_mask_caps_its_dots_but_keeps_counting() {
        assert_eq!(mask_password(0), "");
        assert_eq!(mask_password(3), "•••");
        assert_eq!(mask_password(100).chars().count(), 24, "the drawn dots cap");
        let mut entry = entry();
        for _ in 0..30 {
            entry.key(Keysym::a, Some("a"), mods(false, false));
        }
        assert_eq!(entry.len(), 30, "the typed length stays honest past the cap");
    }
}
