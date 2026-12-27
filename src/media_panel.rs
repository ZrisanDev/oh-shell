//! F11 T4: the control-center panel's media card — the pure decision layer
//! over [`crate::media`], the panel counterpart of [`crate::media_ui`]'s
//! bar island.
//!
//! Selection contract: the card shows a player that is playing OR paused
//! (S3: «pausa, anterior y siguiente» — unlike the island, which hides
//! paused players), playing players preferred, ties broken by bus identity
//! so arrival order can never flip the card. A player that is stopped or
//! reports an unknown status never shows a card: the panel cannot claim a
//! state the player does not report.
//!
//! Command contract (L6): every command is built from the EXACT card the
//! panel renders — identity and owner travel verbatim from the rendered
//! [`PlayerState`], never re-resolved — and the backend rejects a command
//! whose captured owner no longer owns the player. A click can therefore
//! never be retargeted to a replacement player, and a capability the player
//! does not advertise (`Can*` flags) leaves the button drawn dimmed and the
//! press inert.
//!
//! Artwork contract (L11/L14): local files and HTTPS are the only allowed
//! sources (the loader classifies and enforces this); the loader runs only
//! while the panel is open, one request per distinct source, superseded on
//! a source change and cancelled on close or whenever the displayed source
//! disappears — stale artwork never labels a new track.
//!
//! Tests are pure: no bus, no player, no network, no compositor.

use std::sync::Arc;

use tiny_skia::Pixmap;

use crate::layout;
use crate::media::{self, MediaCommandKind, PlaybackStatus, PlayerState};

/// The card's text budget: the same char-safe bound the island uses
/// (shared [`layout::truncate_title`]); the card's text column is the
/// panel's inner width minus the artwork square.
const CARD_TEXT_MAX: usize = 40;

/// Decoded artwork shared with the renderer: an `Arc` clone per frame is a
/// refcount bump — a 4M-pixel pixmap is never copied per frame.
pub type SharedArt = Arc<Pixmap>;

/// One transport button of the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaButton {
    Previous,
    PlayPause,
    Next,
}

/// The media card exactly as the panel renders it: the player snapshot the
/// visible frame was drawn from (identity + owner bound for commands,
/// capabilities for drawing) plus whatever artwork has loaded for its
/// source.
#[derive(Clone)]
pub struct MediaCardModel {
    /// Identity of the displayed player (well-known name suffix).
    pub identity: String,
    /// Unique bus owner captured with the snapshot; commands target
    /// exactly this owner, never a re-resolved one.
    pub owner: String,
    /// `PlaybackStatus` — the card only ever carries Playing or Paused.
    pub status: PlaybackStatus,
    /// One-line title (falls back to the pretty identity).
    pub title: String,
    /// One-line artists (empty when the player sends none).
    pub artists: String,
    /// The exact `mpris:artUrl` this card's artwork state refers to.
    pub art_url: String,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    /// Decoded artwork for [`Self::art_url`], when a load succeeded.
    pub art: Option<SharedArt>,
}

impl MediaCardModel {
    /// Debug without pixel bytes (the artwork event's own convention).
    fn fmt_fields(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaCardModel")
            .field("identity", &self.identity)
            .field("owner", &self.owner)
            .field("status", &self.status)
            .field("title", &self.title)
            .field("artists", &self.artists)
            .field("art_url", &self.art_url)
            .field("can_play", &self.can_play)
            .field("can_pause", &self.can_pause)
            .field("can_go_next", &self.can_go_next)
            .field("can_go_previous", &self.can_go_previous)
            .field(
                "art",
                &self.art.as_ref().map(|p| format!("{}x{}", p.width(), p.height())),
            )
            .finish()
    }
}

impl std::fmt::Debug for MediaCardModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_fields(f)
    }
}

impl PartialEq for MediaCardModel {
    /// Equality means "the same rendered card": pixel payloads compare by
    /// shared-pointer identity (byte-wise equality is a frame test's
    /// business, and a 4M-pixel compare must never run per model build).
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.owner == other.owner
            && self.status == other.status
            && self.title == other.title
            && self.artists == other.artists
            && self.art_url == other.art_url
            && self.can_play == other.can_play
            && self.can_pause == other.can_pause
            && self.can_go_next == other.can_go_next
            && self.can_go_previous == other.can_go_previous
            && self.art.as_ref().map(Arc::as_ptr) == other.art.as_ref().map(Arc::as_ptr)
    }
}

/// The player the card displays, as a pure function of the tracked list:
/// playing players preferred (the island's own determinism), else paused
/// players, ties broken by bus identity. Stopped and unknown-status
/// players never display. `None` = no card (the placeholder draws).
pub fn panel_player(players: &[PlayerState]) -> Option<&PlayerState> {
    let lowest_identity = |status: PlaybackStatus| {
        players
            .iter()
            .filter(|player| player.status == status)
            .min_by(|a, b| a.identity.cmp(&b.identity))
    };
    // Playing players win; only with none playing does a paused player
    // show (S3: the card shows playing OR paused). Ties either way break
    // by bus identity — arrival order can never flip the card.
    lowest_identity(PlaybackStatus::Playing)
        .or_else(|| lowest_identity(PlaybackStatus::Paused))
}

/// The card for the exact `PlayerState` [`panel_player`] returned. `art`
/// is whatever artwork has loaded for [`PlayerState::art_url`] so far.
pub fn panel_card(player: &PlayerState, art: Option<SharedArt>) -> MediaCardModel {
    MediaCardModel {
        identity: player.identity.clone(),
        owner: player.owner.clone(),
        status: player.status,
        title: card_title(player),
        artists: card_artists(player),
        art_url: player.track.art_url.clone(),
        can_play: player.can_play,
        can_pause: player.can_pause,
        can_go_next: player.can_go_next,
        can_go_previous: player.can_go_previous,
        art,
    }
}

/// The card's title line: the track title, falling back to the player's
/// pretty identity so a card is never blank. Char-safe bounded.
fn card_title(player: &PlayerState) -> String {
    let title = if player.track.title.is_empty() {
        crate::pretty_app(&player.identity)
    } else {
        player.track.title.clone()
    };
    layout::truncate_title(&title, CARD_TEXT_MAX)
}

/// The card's artists line: artists joined ", ", empty when none.
/// Char-safe bounded.
fn card_artists(player: &PlayerState) -> String {
    let artists = player.track.artists.join(", ");
    if artists.is_empty() {
        String::new()
    } else {
        layout::truncate_title(&artists, CARD_TEXT_MAX)
    }
}

/// What a play/pause press means for a card: playing pauses (CanPause),
/// paused plays (CanPlay). `None` when the player lacks the capability —
/// the button draws dimmed and the press is inert.
pub fn play_pause_action(
    status: PlaybackStatus,
    can_play: bool,
    can_pause: bool,
) -> Option<MediaCommandKind> {
    match status {
        PlaybackStatus::Playing if can_pause => Some(MediaCommandKind::Pause),
        PlaybackStatus::Paused if can_play => Some(MediaCommandKind::Play),
        _ => None,
    }
}

/// The transport command one media-button press means for the EXACT card
/// the panel renders. Identity and owner travel verbatim (no retargeting,
/// L6); `None` when the button's capability is missing (inert press).
pub fn transport_command(card: &MediaCardModel, button: MediaButton) -> Option<media::MediaCommand> {
    let (identity, owner) = (&card.identity, &card.owner);
    match button {
        MediaButton::Previous if card.can_go_previous => Some(media::MediaCommand::Previous {
            identity: identity.clone(),
            owner: owner.clone(),
        }),
        MediaButton::Next if card.can_go_next => Some(media::MediaCommand::Next {
            identity: identity.clone(),
            owner: owner.clone(),
        }),
        MediaButton::PlayPause => {
            play_pause_action(card.status, card.can_play, card.can_pause).map(|kind| match kind {
                MediaCommandKind::Play => media::MediaCommand::Play {
                    identity: identity.clone(),
                    owner: owner.clone(),
                },
                MediaCommandKind::Pause => media::MediaCommand::Pause {
                    identity: identity.clone(),
                    owner: owner.clone(),
                },
                _ => unreachable!("play_pause_action only maps Play and Pause"),
            })
        }
        _ => None,
    }
}

/// What the panel's artwork state does for one displayed source.
/// `wanted` is the exact rendered card's art URL (`None` = no card or a
/// sourceless card); `requested` is the source an outstanding request or
/// loaded image refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtworkPlan {
    /// A distinct new source: supersede (the old image must not label the
    /// new track) and request.
    Request(String),
    /// The displayed source disappeared (or became invalid): cancel so
    /// stale artwork never lingers (L14's consumer contract).
    Cancel,
    /// Source unchanged: hold — in flight or loaded, never a duplicate
    /// network fetch.
    Hold,
}

pub fn artwork_plan(wanted: Option<&str>, requested: Option<&str>) -> ArtworkPlan {
    match (wanted, requested) {
        (Some(url), Some(prev)) if url == prev => ArtworkPlan::Hold,
        (Some(url), _) => ArtworkPlan::Request(url.to_string()),
        (None, Some(_)) => ArtworkPlan::Cancel,
        (None, None) => ArtworkPlan::Hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(identity: &str, status: PlaybackStatus) -> PlayerState {
        PlayerState {
            identity: identity.to_string(),
            owner: format!(":1.{identity}"),
            status,
            ..Default::default()
        }
    }

    fn playing(identity: &str) -> PlayerState {
        player(identity, PlaybackStatus::Playing)
    }

    fn paused(identity: &str) -> PlayerState {
        player(identity, PlaybackStatus::Paused)
    }

    fn card_with(status: PlaybackStatus, can_play: bool, can_pause: bool) -> MediaCardModel {
        MediaCardModel {
            identity: "spotify".into(),
            owner: ":1.42".into(),
            status,
            title: "Song".into(),
            artists: "Artist".into(),
            art_url: String::new(),
            can_play,
            can_pause,
            can_go_next: true,
            can_go_previous: true,
            art: None,
        }
    }

    // --- selection ---

    #[test]
    fn card_prefers_playing_and_breaks_ties_by_identity() {
        let players = vec![playing("zebra"), paused("alpha"), playing("apple")];
        let shown = panel_player(&players).expect("a card for playing players");
        assert_eq!(shown.identity, "apple", "playing players win, ties by identity");
    }

    #[test]
    fn card_shows_a_paused_player_when_nothing_plays() {
        let players = vec![paused("alpha"), player("beta", PlaybackStatus::Stopped)];
        let shown = panel_player(&players).expect("paused players show a card");
        assert_eq!(shown.identity, "alpha");
        assert_eq!(shown.status, PlaybackStatus::Paused);
    }

    #[test]
    fn card_hides_stopped_unknown_and_empty_lists() {
        for status in [PlaybackStatus::Stopped, PlaybackStatus::Unknown] {
            assert!(panel_player(&[player("only", status)]).is_none());
        }
        assert!(panel_player(&[]).is_none());
    }

    // --- texts ---

    #[test]
    fn card_texts_fall_back_and_stay_bounded() {
        let mut p = playing("spotify");
        p.track.title = "Song".into();
        p.track.artists = vec!["A".into(), "B".into()];
        let c = panel_card(&p, None);
        assert_eq!(c.title, "Song");
        assert_eq!(c.artists, "A, B");

        let mut bare = playing("chromium.instance918");
        bare.track.artists = vec!["Only Artist".into()];
        let c = panel_card(&bare, None);
        assert_eq!(c.title, crate::pretty_app("chromium.instance918"));
        assert_eq!(c.artists, "Only Artist");

        let mut long = playing("spotify");
        long.track.title = "x".repeat(200);
        let c = panel_card(&long, None);
        assert!(c.title.chars().count() <= CARD_TEXT_MAX, "title stays bounded");
    }

    // --- commands ---

    #[test]
    fn play_pause_respects_capabilities() {
        assert_eq!(
            play_pause_action(PlaybackStatus::Playing, true, true),
            Some(MediaCommandKind::Pause)
        );
        assert_eq!(play_pause_action(PlaybackStatus::Playing, true, false), None);
        assert_eq!(
            play_pause_action(PlaybackStatus::Paused, true, true),
            Some(MediaCommandKind::Play)
        );
        assert_eq!(play_pause_action(PlaybackStatus::Paused, false, true), None);
    }

    #[test]
    fn transport_commands_target_the_exact_rendered_card() {
        let mut card = card_with(PlaybackStatus::Playing, true, true);
        card.identity = "spotify".into();
        card.owner = ":1.42".into();
        assert_eq!(
            transport_command(&card, MediaButton::PlayPause),
            Some(media::MediaCommand::Pause {
                identity: "spotify".into(),
                owner: ":1.42".into(),
            })
        );
        assert_eq!(
            transport_command(&card, MediaButton::Next),
            Some(media::MediaCommand::Next {
                identity: "spotify".into(),
                owner: ":1.42".into(),
            })
        );
        assert_eq!(
            transport_command(&card, MediaButton::Previous),
            Some(media::MediaCommand::Previous {
                identity: "spotify".into(),
                owner: ":1.42".into(),
            })
        );

        // Capabilities gate: missing CanGoNext (or a missing pause
        // capability above) leaves the press inert.
        card.can_go_next = false;
        assert_eq!(transport_command(&card, MediaButton::Next), None);
    }

    // --- artwork plan ---

    #[test]
    fn artwork_plan_requests_a_new_source() {
        assert_eq!(
            artwork_plan(Some("https://cdn.example/cover.png"), None),
            ArtworkPlan::Request("https://cdn.example/cover.png".into())
        );
    }

    #[test]
    fn artwork_plan_holds_while_the_source_is_current() {
        assert_eq!(
            artwork_plan(Some("https://cdn.example/cover.png"), Some("https://cdn.example/cover.png")),
            ArtworkPlan::Hold,
            "in flight or loaded — never a duplicate network fetch"
        );
    }

    #[test]
    fn artwork_plan_supersedes_a_changed_source() {
        assert_eq!(
            artwork_plan(Some("https://cdn.example/next.png"), Some("https://cdn.example/old.png")),
            ArtworkPlan::Request("https://cdn.example/next.png".into())
        );
    }

    #[test]
    fn artwork_plan_cancels_when_the_source_disappears() {
        assert_eq!(artwork_plan(None, Some("https://cdn.example/old.png")), ArtworkPlan::Cancel);
        assert_eq!(artwork_plan(None, None), ArtworkPlan::Hold, "nothing outstanding, nothing to do");
    }
}
