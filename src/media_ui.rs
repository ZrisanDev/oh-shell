//! F11 S2: the bar's media island — the UI seam over [`crate::media`].
//!
//! Pure decision layer plus one [`layout::Module`]: which tracked player the
//! island displays, the text it shows, and the island geometry it claims.
//! The geometry reuses the clock module's exact shape (one centered text
//! item, `text_padding` on each side) so the island inherits the bar's
//! existing layout and render invariants — the renderer needs no new item
//! kind. T3 adds artwork, T4 the control-center panel; nothing here draws
//! controls or art yet.
//!
//! S2 contract: the island exists only while some tracked player is
//! actively playing. When nothing plays the module contributes no content,
//! so the layout drops the whole island — no reserved space, exactly like a
//! missing focused app. Paused players stay in [`layout::BarState::media`]
//! (the control-center panel needs them in T4); they simply never display.
//!
//! Determinism contract: the displayed player is a pure function of the
//! player LIST, never of arrival order — playing players win, ties break by
//! bus identity (the same ordering `MediaEvent::Started` guarantees), so
//! the same player set always lights the same island.
//!
//! No real player, audio stack or user config is touched: everything here
//! consumes plain [`PlayerState`] values the backend already parsed.

use crate::config::ModuleKind;
use crate::layout::{self, IslandItem, ModuleContent, Rect, TextMeasure};
use crate::media::{PlaybackStatus, PlayerState};
use crate::theme::Theme;

/// The island's text is bounded exactly like the focused-app title
/// ([`layout::truncate_title`], chars-safe): over-long track metadata
/// cannot stretch the centered island cluster.
pub const MEDIA_TEXT_MAX: usize = 40;

/// The player the island displays, as a pure function of the tracked list:
/// actively playing players only, ties broken by identity so arrival order
/// can never flip the choice. `None` means nothing is playing — the island
/// hides (S2).
pub fn displayed_player(players: &[PlayerState]) -> Option<&PlayerState> {
    players
        .iter()
        .filter(|player| player.status == PlaybackStatus::Playing)
        .min_by(|a, b| a.identity.cmp(&b.identity))
}

/// The island's one-line text: «title · artists» while both exist, falling
/// back to whichever the player provides, and finally to the player's
/// identity (pretty-printed like the focused app) so a playing player is
/// never blank. Bounded to [`MEDIA_TEXT_MAX`] chars with an ellipsis.
pub fn island_text(player: &PlayerState) -> String {
    let artists = player.track.artists.join(", ");
    let text = match (player.track.title.is_empty(), artists.is_empty()) {
        (false, false) => format!("{} · {}", player.track.title, artists),
        (false, true) => player.track.title.clone(),
        (true, false) => artists,
        (true, true) => crate::pretty_app(&player.identity),
    };
    layout::truncate_title(&text, MEDIA_TEXT_MAX)
}

/// Media island: song + artist while a player plays; absent otherwise.
#[derive(Clone, Debug)]
pub struct MediaModule {
    id: String,
}

impl MediaModule {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

impl layout::Module for MediaModule {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> ModuleKind {
        ModuleKind::Media
    }

    fn content(
        &self,
        state: &layout::BarState,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
        available: f32,
    ) -> Option<ModuleContent> {
        // Hidden while nothing is actively playing (S2): `None` makes the
        // layout drop the whole island, so idle bars reserve no space.
        let player = displayed_player(&state.media)?;
        let text = island_text(player);
        // BLOCK (review): the 40-char cap bounds the STRING, not the DRAWN
        // width. Fit the text to the width this module may actually occupy
        // (the layout's refit pass feeds the exact leftover); when not even
        // the ellipsis fits, the island omits itself.
        let text = fit_to_width(
            &text,
            available - theme.island.text_padding * 2.0,
            theme.text.size,
            measure,
        )?;
        let text_width = measure.measure(&text, theme.text.size);
        let y = (theme.island.height - theme.text.line_height) / 2.0;
        Some(ModuleContent {
            width: text_width + theme.island.text_padding * 2.0,
            items: vec![IslandItem::Media {
                rect: Rect::new(theme.island.text_padding, y, text_width, theme.text.line_height),
                text,
                color: theme.fg,
            }],
        })
    }
}

/// Longest char-safe prefix of `text` whose measured width — with a
/// trailing ellipsis whenever anything is dropped — fits `max_width`.
/// `None` when not even the bare ellipsis fits (the island omits itself;
/// the panel card draws nothing). Shared with the renderer: the control
/// center's card fits its title/artists to the MEASURED text column,
/// same class as the L9 island finding.
pub(crate) fn fit_to_width(
    text: &str,
    max_width: f32,
    font_size: f32,
    measure: &mut dyn TextMeasure,
) -> Option<String> {
    // `!(x > 0)` also rejects NaN: an unusable budget omits the island.
    if !(max_width > 0.0) {
        return None;
    }
    if measure.measure(text, font_size) <= max_width {
        return Some(text.to_string());
    }
    const ELLIPSIS: &str = "…";
    if measure.measure(ELLIPSIS, font_size) > max_width {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    // Invariant: a prefix of `low` chars fits, one of `high` does not (the
    // full text never fits here — it was measured above).
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = low + (high - low + 1) / 2;
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        if measure.measure(&candidate, font_size) <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut fitted: String = chars[..low].iter().collect();
    fitted.push('…');
    Some(fitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{FixedMeasure, Module};
    use crate::media;

    /// A player with the given identity/status and simple track metadata
    /// (title "Song", one artist "Artist") unless overridden.
    fn player(identity: &str, status: PlaybackStatus) -> PlayerState {
        PlayerState {
            identity: identity.into(),
            status,
            track: media::TrackMeta {
                title: "Song".into(),
                artists: vec!["Artist".into()],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn measure() -> FixedMeasure {
        FixedMeasure::new(7.0)
    }

    // ------------------------------------------------------------------
    // Displayed-player selection (deterministic, playing-only)
    // ------------------------------------------------------------------

    #[test]
    fn playing_players_win_over_paused_and_stopped() {
        let players = [
            player("amberol", PlaybackStatus::Paused),
            player("spotify", PlaybackStatus::Playing),
            player("firefox", PlaybackStatus::Stopped),
            player("mpv", PlaybackStatus::Unknown),
        ];
        let shown = displayed_player(&players).expect("a player is playing");
        assert_eq!(shown.identity, "spotify");
    }

    #[test]
    fn ties_break_by_identity_regardless_of_arrival_order() {
        let a = player("amberol", PlaybackStatus::Playing);
        let b = player("spotify", PlaybackStatus::Playing);
        for order in [
            vec![a.clone(), b.clone()],
            vec![b.clone(), a.clone()],
        ] {
            let shown = displayed_player(&order).expect("a player is playing");
            assert_eq!(shown.identity, "amberol", "lowest identity must win");
        }
    }

    #[test]
    fn nothing_playing_hides_the_island() {
        let players = [
            player("amberol", PlaybackStatus::Paused),
            player("firefox", PlaybackStatus::Stopped),
            player("mpv", PlaybackStatus::Unknown),
        ];
        assert!(displayed_player(&players).is_none(), "paused is not active");
        assert!(displayed_player(&[]).is_none(), "no players, no island");
    }

    // ------------------------------------------------------------------
    // Island text («title · artists», bounded)
    // ------------------------------------------------------------------

    #[test]
    fn text_is_title_dot_artists() {
        let mut p = player("spotify", PlaybackStatus::Playing);
        p.track.title = "Fake Song".into();
        p.track.artists = vec!["Fake Artist".into(), "Second".into()];
        assert_eq!(island_text(&p), "Fake Song · Fake Artist, Second");
    }

    #[test]
    fn missing_artists_falls_back_to_the_title_only() {
        let mut p = player("spotify", PlaybackStatus::Playing);
        p.track.artists.clear();
        assert_eq!(island_text(&p), "Song");
    }

    #[test]
    fn missing_title_falls_back_to_the_artists_only() {
        let mut p = player("spotify", PlaybackStatus::Playing);
        p.track.title.clear();
        assert_eq!(island_text(&p), "Artist");
    }

    #[test]
    fn blank_metadata_falls_back_to_the_pretty_identity() {
        let p = PlayerState {
            identity: "spotify".into(),
            status: PlaybackStatus::Playing,
            ..Default::default()
        };
        assert_eq!(island_text(&p), "Spotify", "same naming as the focused app");
    }

    #[test]
    fn over_long_text_truncates_with_an_ellipsis_chars_safe() {
        let mut p = player("spotify", PlaybackStatus::Playing);
        p.track.title = "Una canción con un título bastante largo de lo razonable".into();
        let text = island_text(&p);
        assert!(
            text.chars().count() <= MEDIA_TEXT_MAX + 1,
            "truncated text stays bounded, got {} chars: {text}",
            text.chars().count()
        );
        assert!(text.ends_with('…'), "expected an ellipsis, got {text}");

        // Exactly MEDIA_TEXT_MAX chars pass through untouched (title-only
        // path, so the helper's artist cannot pad the length).
        let mut exact = player("spotify", PlaybackStatus::Playing);
        exact.track.title = "x".repeat(MEDIA_TEXT_MAX);
        exact.track.artists.clear();
        assert_eq!(island_text(&exact), "x".repeat(MEDIA_TEXT_MAX));
    }

    // ------------------------------------------------------------------
    // Module content (clock-shaped, hidden when idle)
    // ------------------------------------------------------------------

    #[test]
    fn content_is_one_media_item_with_clock_geometry() {
        let module = MediaModule::new("media");
        let state = layout::BarState {
            media: vec![player("spotify", PlaybackStatus::Playing)],
            ..layout::test_bar_state()
        };
        let theme = crate::theme::default_theme().expect("default theme");
        let content = module
            .content(&state, &theme, &mut measure(), f32::MAX)
            .expect("playing player yields content");
        assert_eq!(content.items.len(), 1);
        let IslandItem::Media { rect, text, color } = &content.items[0] else {
            panic!("expected a media item");
        };
        assert_eq!(text, "Song · Artist");
        assert_eq!(*color, theme.fg);
        // Clock invariant: text starts after one padding, vertically
        // centered; the module width is text + padding on each side.
        let text_width = "Song · Artist".chars().count() as f32 * 7.0;
        assert_eq!(rect.x, theme.island.text_padding);
        assert_eq!(rect.y, (theme.island.height - theme.text.line_height) / 2.0);
        assert_eq!(content.width, text_width + theme.island.text_padding * 2.0);
    }

    #[test]
    fn content_is_none_when_nothing_is_playing() {
        let module = MediaModule::new("media");
        for status in [PlaybackStatus::Paused, PlaybackStatus::Stopped, PlaybackStatus::Unknown] {
            let state = layout::BarState {
                media: vec![player("amberol", status)],
                ..layout::test_bar_state()
            };
            let theme = crate::theme::default_theme().expect("default theme");
            assert!(
                module.content(&state, &theme, &mut measure(), f32::MAX).is_none(),
                "{status:?} must not take island space"
            );
        }
    }

    #[test]
    fn content_fits_the_text_to_the_available_width() {
        // BLOCK (review): the 40-char cap alone cannot bound the DRAWN
        // width — a wide font or a narrow refit budget overflows. The
        // content must fit by the actual available width, ellipsis marked.
        let module = MediaModule::new("media");
        let state = layout::BarState {
            media: vec![player("spotify", PlaybackStatus::Playing)],
            ..layout::test_bar_state()
        };
        let theme = crate::theme::default_theme().expect("default theme");
        // "Song · Artist" = 13 chars × 7px = 91px + 28 padding = 119 > 100.
        let content = module
            .content(&state, &theme, &mut measure(), 100.0)
            .expect("the text still fits truncated");
        let IslandItem::Media { text, .. } = &content.items[0] else {
            panic!("expected a media item");
        };
        assert!(
            content.width <= 100.0,
            "fitted content must respect the available width, got {}",
            content.width
        );
        assert_eq!(text, "Song · Ar…", "longest prefix that fits + ellipsis");

        // Ample width keeps the full text untouched.
        let content = module
            .content(&state, &theme, &mut measure(), 500.0)
            .expect("ample width");
        let IslandItem::Media { text, .. } = &content.items[0] else {
            panic!("expected a media item");
        };
        assert_eq!(text, "Song · Artist");
    }

    #[test]
    fn content_is_omitted_when_even_the_ellipsis_does_not_fit() {
        // BLOCK (review): omit the island rather than draw an overflowing
        // one — a few pixels of strip cannot hold track text.
        let module = MediaModule::new("media");
        let state = layout::BarState {
            media: vec![player("spotify", PlaybackStatus::Playing)],
            ..layout::test_bar_state()
        };
        let theme = crate::theme::default_theme().expect("default theme");
        for available in [0.0, 20.0, 27.0] {
            assert!(
                module.content(&state, &theme, &mut measure(), available).is_none(),
                "available {available}px cannot hold the island"
            );
        }
        // At the floor (ellipsis 7px + 28 padding = 35) it shows the bare
        // ellipsis instead of omitting.
        let content = module
            .content(&state, &theme, &mut measure(), 35.0)
            .expect("the bare ellipsis fits");
        let IslandItem::Media { text, .. } = &content.items[0] else {
            panic!("expected a media item");
        };
        assert_eq!(text, "…");
        assert_eq!(content.width, 35.0);
    }
}
