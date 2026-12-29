//! Reactive MPRIS media-player backend (F11 T1, specs S1/S5).
//!
//! [`watch`] is a blocking loop meant to run in its own `std::thread`,
//! mirroring the SNI tray client in `tray`: D-Bus events are pushed as typed
//! [`MediaEvent`]s into the calloop channel, never polled. Every MPRIS player
//! on the session bus (`org.mpris.MediaPlayer2.*`) is tracked independently,
//! so Spotify, Firefox, YouTube and any compatible player appear as separate
//! [`PlayerState`]s. The backend is deliberately decoupled from the audio
//! backend (F10, `audio.rs`): no shared channels, state or lifecycle — spec S5
//! keeps MPRIS independent of audio.
//!
//! Lifecycle is signal-driven end to end: `NameOwnerChanged` announces players
//! appearing and vanishing, `org.freedesktop.DBus.Properties`'
//! `PropertiesChanged` carries metadata/playback updates, and the MPRIS
//! `Seeked` signal carries seeks. The only synchronous work is the initial
//! snapshot and the property re-read each signal triggers; nothing runs on a
//! timer.
//!
//! The F11 risk invariants (verification round 2):
//! - **No polling.** The loop blocks on the bus signal queue; the only
//!   recurring wait is the bounded reconnect backoff after a bus failure.
//! - **No stale-owner effects, in either direction.** Inbound signals are
//!   correlated by the sender's unique bus name against the owner resolved
//!   for that player; anything from another owner is dropped, and lifecycle
//!   signals are accepted only from `org.freedesktop.DBus` itself. Commands
//!   dispatch to the unique owner the watcher CAPTURED for that identity,
//!   after re-verifying it still owns the well-known name: a replacement
//!   that acquired the name later can never receive an old player's queued
//!   command, and a vanished player fails the call as
//!   [`MediaEvent::CommandFailed`].
//! - **No unbounded waits.** Every D-Bus method call goes out on a connection
//!   built with a bounded `method_timeout`, so a wedged player cannot hang
//!   the backend, and failure reasons are capped before they reach events.
//! - **No subscription races.** The signal match rule is installed (with a
//!   bounded queue) BEFORE the `ListNames` snapshot, so players acquired
//!   mid-snapshot are queued, not lost; snapshot and signal paths deduplicate
//!   on the tracked identity set, and repeated lifecycle signals carrying
//!   the already-captured owner are no-ops.
//! - **Real termination.** `MediaHandle::shutdown()`/drop cancels the watcher
//!   and wakes an idle loop with a broadcast pill, so the backend exits even
//!   when nothing is happening and never sleeps through cancellation during
//!   reconnect backoff.
//!
//! A player that claims its name before exporting its interface (the usual
//! startup order) is not lost when the snapshot's first read fails: the first
//! signal it emits afterwards triggers a sender-driven recovery — no timers,
//! no polling.
//! Commands arrive on an `std::sync::mpsc` channel (F10 `AudioHandle`
//! pattern): [`spawn`] returns the owning handle, `send` is a nonblocking
//! enqueue, and the backend stops on [`MediaCommand::Shutdown`], handle drop,
//! or event-receiver loss.
//!
//! Tests never touch a real session bus: each integration test spawns its own
//! private `dbus-daemon` and serves fake MPRIS players on it (see `tests`).
//!
//! No tokio runtime is involved: zbus is built with its `async-io` runtime and
//! this module only uses the blocking API.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender as CommandSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use calloop::channel::Sender;
use zbus::blocking::MessageIterator;
use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::blocking::fdo::DBusProxy;
use zbus::message::Type;
use zbus::zvariant::OwnedValue;
use zbus::MatchRule;

/// Prefix of every MPRIS player's well-known bus name.
pub const BUS_NAME_PREFIX: &str = "org.mpris.MediaPlayer2.";
/// Object path of every MPRIS player root object.
pub const PLAYER_PATH: &str = "/org/mpris/MediaPlayer2";
/// Interface exposing transport and metadata.
pub const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
/// Standard D-Bus properties interface.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// Bound on the bus signal queue, mirroring `tray`'s: a burst racing the
/// snapshot is queued, never lost, and can never grow unboundedly.
const SIGNAL_QUEUE: usize = 256;
/// Wall-clock ceiling for ONE D-Bus method call. A wedged player or a dying
/// bus fails the call instead of hanging the backend (F11 risk: unbounded
/// waits). Shortened under test.
#[cfg(not(test))]
const METHOD_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const METHOD_TIMEOUT: Duration = Duration::from_secs(2);
/// Cap on failure-reason strings pushed into [`MediaEvent::CommandFailed`],
/// mirroring the audio backend's bounded reasons.
const REASON_LIMIT: usize = 200;
/// Maximum slice of one reconnect-backoff sleep: shutdown/drop must be able
/// to interrupt the wait between slices instead of after the whole delay.
const BACKOFF_STEP: Duration = Duration::from_millis(100);
/// Interface of the wake pill broadcast that interrupts an idle watch loop
/// parked in `signals.next()` (shutdown/drop). Treated as a pill only when
/// our own cancellation flag is set, so spoofed broadcasts are ignored.
pub const WATCH_WAKE_INTERFACE: &str = "com.ohshell.media";
/// Member of the wake pill broadcast.
const WATCH_WAKE_MEMBER: &str = "Shutdown";

/// Shared cancellation and tracking state between the watch thread, the
/// command worker, and the owning [`MediaHandle`].
struct WatchControl {
    /// Bus address the backend runs against (`None` = session bus); the wake
    /// pill must be emitted on the SAME private bus the tests use.
    address: Option<String>,
    /// Set by `shutdown()`/`drop`; the watch loop exits on the next message
    /// or backoff slice that observes it.
    cancelled: AtomicBool,
    /// The players the WATCHER currently tracks, keyed by identity. The
    /// captured `owner` unique names are what commands dispatch against, so
    /// a replacement that acquired the name later can never receive an old
    /// player's command.
    tracked: Mutex<HashMap<String, PlayerState>>,
    /// Lazily built connection used to broadcast the wake pill.
    waker: Mutex<Option<zbus::blocking::Connection>>,
    /// Set by the watch thread right before it returns, whatever the reason;
    /// tests use it to assert that shutdown/drop actually terminate it.
    exited: AtomicBool,
    /// Test-only: holds the watch thread before it connects, making shutdown-
    /// before-subscription interleavings deterministic.
    hold_startup: AtomicBool,
}

impl WatchControl {
    fn new(address: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            address,
            cancelled: AtomicBool::new(false),
            tracked: Mutex::new(HashMap::new()),
            waker: Mutex::new(None),
            exited: AtomicBool::new(false),
            hold_startup: AtomicBool::new(false),
        })
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn is_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Mark the watcher cancelled. Splitting the flag from the pill keeps
    /// callers (the UI) non-blocking.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Wake an idle watch loop blocked in `signals.next()` with one broadcast
    /// pill from a separate connection (the bus never echoes broadcasts to
    /// their sender, so the pill must come from here). Best-effort: with the
    /// bus gone, the loop is in bounded backoff and exits on the flag.
    fn emit_wake_pill(&self) {
        let mut waker = lock_map(&self.waker);
        if waker.is_none() {
            let built = match self.address.as_deref() {
                Some(address) => ConnectionBuilder::address(address),
                None => ConnectionBuilder::session(),
            }
            .and_then(|builder| builder.method_timeout(METHOD_TIMEOUT).build());
            *waker = built.ok();
        }
        if let Some(connection) = waker.as_ref() {
            let _ = connection.emit_signal(
                None::<&str>,
                PLAYER_PATH,
                WATCH_WAKE_INTERFACE,
                WATCH_WAKE_MEMBER,
                &(),
            );
        }
    }
}

/// Lock a mutex tolerating poisoning, mirroring the repo's `lock_state`
/// pattern: a panicked thread must not wedge the backend.
fn lock_map<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Cancel the watcher and wake it from a DETACHED thread: `shutdown()` must
/// never block the UI on bus work (the pill's connect+emit is bounded by
/// `METHOD_TIMEOUT` but happens off-thread).
fn cancel_and_wake_detached(control: &Arc<WatchControl>) {
    control.cancel();
    let control = Arc::clone(control);
    let _ = std::thread::Builder::new()
        .name("oh-shell-media-wake".into())
        .spawn(move || control.emit_wake_pill());
}

/// MPRIS `PlaybackStatus` property.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    #[default]
    Paused,
    Stopped,
    /// Unrecognized string from a nonconforming player; preserved like
    /// `tray::TrayStatus::Unknown`.
    Unknown,
}

impl PlaybackStatus {
    /// Parse the MPRIS string form; unknown values stay [`Self::Unknown`].
    pub fn parse(text: &str) -> Self {
        match text {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            "Stopped" => Self::Stopped,
            _ => Self::Unknown,
        }
    }

    /// The MPRIS string form (used by tests' fake players).
    fn as_str(self) -> &'static str {
        match self {
            PlaybackStatus::Playing => "Playing",
            PlaybackStatus::Paused => "Paused",
            PlaybackStatus::Stopped => "Stopped",
            PlaybackStatus::Unknown => "Unknown",
        }
    }
}

/// One track's metadata subset, extracted from the MPRIS `Metadata` `a{sv}`.
/// Missing or wrongly typed fields degrade to defaults, mirroring
/// `tray::ItemProperties`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackMeta {
    /// `xesam:title`.
    pub title: String,
    /// `xesam:artist` (spec: string array; some players send one string).
    pub artists: Vec<String>,
    /// `xesam:album`.
    pub album: String,
    /// `mpris:artUrl` — artwork URL for T3.
    pub art_url: String,
    /// `mpris:length` in microseconds, when declared and non-negative.
    pub length_micros: Option<u64>,
    /// `mpris:trackid` object path, when declared: the MPRIS
    /// `SetPosition` target.
    pub track_id: Option<String>,
}

impl TrackMeta {
    /// Extract the metadata subset from an MPRIS `Metadata`-shaped map.
    pub fn from_metadata(map: &HashMap<String, OwnedValue>) -> Self {
        Self {
            title: string_property(map, "xesam:title").unwrap_or_default(),
            artists: string_list_property(map, "xesam:artist"),
            album: string_property(map, "xesam:album").unwrap_or_default(),
            art_url: string_property(map, "mpris:artUrl").unwrap_or_default(),
            length_micros: u64_property(map, "mpris:length"),
            track_id: track_id_property(map),
        }
    }
}

/// One MPRIS player as the backend currently sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayerState {
    /// Identity: the well-known name minus [`BUS_NAME_PREFIX`] (e.g.
    /// `spotify`, `chromium.instance918`).
    pub identity: String,
    /// Full well-known bus name.
    pub bus_name: String,
    /// Unique bus name (`:1.42`) resolved for the player at last refresh;
    /// the correlation key for inbound signals.
    pub owner: String,
    /// `PlaybackStatus`.
    pub status: PlaybackStatus,
    /// `Metadata` subset (title, artists, art URL, length).
    pub track: TrackMeta,
    /// `Position` in microseconds, when readable.
    pub position_micros: Option<u64>,
    /// `CanPlay`.
    pub can_play: bool,
    /// `CanPause`.
    pub can_pause: bool,
    /// `CanGoNext`.
    pub can_go_next: bool,
    /// `CanGoPrevious`.
    pub can_go_previous: bool,
    /// `CanSeek`.
    pub can_seek: bool,
}

impl PlayerState {
    /// Build a state from a full `Properties.GetAll` map of one player.
    pub fn from_properties(
        identity: &str,
        owner: &str,
        props: &HashMap<String, OwnedValue>,
    ) -> Self {
        let status = string_property(props, "PlaybackStatus")
            .map(|text| PlaybackStatus::parse(&text))
            .unwrap_or(PlaybackStatus::Unknown);
        // `Metadata` is one `a{sv}` property INSIDE the GetAll map; unwrap it
        // before parsing the track subset.
        let metadata = props
            .get("Metadata")
            .and_then(|value| value.try_clone().ok())
            .and_then(|value| HashMap::<String, OwnedValue>::try_from(value).ok())
            .unwrap_or_default();
        Self {
            identity: identity.to_string(),
            bus_name: player_bus_name(identity).unwrap_or_default(),
            owner: owner.to_string(),
            status,
            track: TrackMeta::from_metadata(&metadata),
            position_micros: u64_property(props, "Position"),
            can_play: bool_property(props, "CanPlay"),
            can_pause: bool_property(props, "CanPause"),
            can_go_next: bool_property(props, "CanGoNext"),
            can_go_previous: bool_property(props, "CanGoPrevious"),
            can_seek: bool_property(props, "CanSeek"),
        }
    }

    /// Whether the player is paused (`Paused` status) — the UI's "show the
    /// pause icon" bit (S3).
    pub fn paused(&self) -> bool {
        self.status == PlaybackStatus::Paused
    }

    /// Whether the player reports an active playback (`Playing`).
    pub fn is_playing(&self) -> bool {
        self.status == PlaybackStatus::Playing
    }
}

/// Advances the estimated position of every Playing player by
/// `elapsed_micros`, capped at its declared length. Returns whether any
/// player moved. The dashboard's 500ms tick calls this only while it is
/// open; a real `Position`/`Seeked` event overwrites the estimate, so the
/// drift can never outlive the next signal.
pub fn advance_positions(players: &mut [PlayerState], elapsed_micros: u64) -> bool {
    let mut moved = false;
    for player in players.iter_mut() {
        if player.status != PlaybackStatus::Playing {
            continue;
        }
        let Some(position) = player.position_micros else {
            continue;
        };
        let mut next = position.saturating_add(elapsed_micros);
        if let Some(length) = player.track.length_micros {
            // Never past the end, and never backwards for a player that
            // already reports a position beyond its length.
            next = next.min(length).max(position);
        }
        if next != position {
            player.position_micros = Some(next);
            moved = true;
        }
    }
    moved
}

/// The artwork source for the displayed player: its own `mpris:artUrl`,
/// else the art of another player that provably represents the SAME
/// playback (same declared length and same playback status) and exposes
/// one. Browsers are the motivating case: Brave and
/// plasma-browser-integration are one playback, but only one of them
/// carries the cover. Returns a borrowed URL for the loader.
pub fn artwork_source<'a>(
    players: &'a [PlayerState],
    displayed: &'a PlayerState,
) -> Option<&'a str> {
    if !displayed.track.art_url.is_empty() {
        return Some(displayed.track.art_url.as_str());
    }
    let length = displayed.track.length_micros?;
    players
        .iter()
        .filter(|player| player.identity != displayed.identity)
        .filter(|player| {
            player.track.length_micros == Some(length) && player.status == displayed.status
        })
        .filter(|player| !player.track.art_url.is_empty())
        .min_by(|a, b| a.identity.cmp(&b.identity))
        .map(|player| player.track.art_url.as_str())
}

/// Read one string-typed property (copy of `tray`'s helper).
fn string_property(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let value = map.get(key)?.try_clone().ok()?;
    String::try_from(value).ok()
}

/// Read a string-list property: spec-typed `as`, degrading to one bare
/// string, because some players send `xesam:artist` as `s` (same tolerance
/// `tray::path_property` applies to SNI `Menu`).
fn string_list_property(map: &HashMap<String, OwnedValue>, key: &str) -> Vec<String> {
    let Some(value) = map.get(key).and_then(|value| value.try_clone().ok()) else {
        return Vec::new();
    };
    if let Ok(list) = Vec::<String>::try_from(value) {
        return list;
    }
    // The first attempt consumed the clone; clone again for the fallback.
    map.get(key)
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| String::try_from(value).ok())
        .map(|text| vec![text])
        .unwrap_or_default()
}

/// Read one `x` property as non-negative microseconds (`None` when missing,
/// wrongly typed, or negative).
fn u64_property(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u64> {
    let value = map.get(key)?.try_clone().ok()?;
    i64::try_from(value).ok()?.try_into().ok()
}

/// Read `mpris:trackid` as its object-path text. A malformed or wrongly
/// typed value is no track id (the seek press stays inert).
fn track_id_property(map: &HashMap<String, OwnedValue>) -> Option<String> {
    let value = map.get("mpris:trackid")?.try_clone().ok()?;
    zbus::zvariant::ObjectPath::try_from(value)
        .ok()
        .map(|path| path.to_string())
}

/// Read one `b` property (`false` when missing — capabilities are never
/// invented for players that do not declare them).
fn bool_property(map: &HashMap<String, OwnedValue>, key: &str) -> bool {
    map.get(key)
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| bool::try_from(value).ok())
        .unwrap_or(false)
}

/// Typed events pushed to the parent's calloop channel.
#[derive(Clone, Debug, PartialEq)]
pub enum MediaEvent {
    /// Full snapshot, sent on connect and after every reconnect. Sorted by
    /// identity for determinism.
    Started(Vec<PlayerState>),
    /// A player acquired its MPRIS name.
    Appeared(PlayerState),
    /// A tracked player's properties changed (only sent when something
    /// actually changed, mirroring the audio backend's diffed snapshots).
    Updated(PlayerState),
    /// A tracked player's name vanished. The string is the identity.
    Removed(String),
    /// A tracked player seeked (MPRIS `Seeked`, microseconds).
    Seeked {
        identity: String,
        position_micros: u64,
    },
    /// The session-bus connection was lost: every previously tracked
    /// player is stale. The UI must drop its retained list — an island
    /// that keeps "playing" a song nobody can play is a lie. Reconnects
    /// re-snapshot with a fresh `Started`.
    Lost(String),
    /// A command could not be delivered; the UI stays consistent because the
    /// next state event always wins.
    CommandFailed {
        identity: String,
        command: MediaCommandKind,
        reason: String,
    },
}

/// Transport commands MPRIS players accept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCommandKind {
    PlayPause,
    Play,
    Pause,
    Next,
    Previous,
    Stop,
    /// MPRIS `SetPosition`: the seek slider's committed value.
    SetPosition,
}

impl MediaCommandKind {
    /// The MPRIS method name for this command.
    fn method_name(self) -> &'static str {
        match self {
            MediaCommandKind::PlayPause => "PlayPause",
            MediaCommandKind::Play => "Play",
            MediaCommandKind::Pause => "Pause",
            MediaCommandKind::Next => "Next",
            MediaCommandKind::Previous => "Previous",
            MediaCommandKind::Stop => "Stop",
            MediaCommandKind::SetPosition => "SetPosition",
        }
    }
}

/// Commands from the UI to the backend; all of them are nonblocking sends.
/// `identity` names the player and `owner` is the unique bus name captured
/// from the [`PlayerState`] the user actually saw — immutable through the
/// queue and never rebound: the backend dispatches to exactly that owner and
/// rejects the command if it no longer owns the player's well-known name, so
/// a replacement player can never receive a stale click.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaCommand {
    PlayPause { identity: String, owner: String },
    Play { identity: String, owner: String },
    Pause { identity: String, owner: String },
    Next { identity: String, owner: String },
    Previous { identity: String, owner: String },
    Stop { identity: String, owner: String },
    /// Seek the exact drawn player to `position_micros` of `track_id`.
    SetPosition {
        identity: String,
        owner: String,
        track_id: String,
        position_micros: u64,
    },
}

impl MediaCommand {
    /// The `(identity, owner, kind)` a transport command carries.
    fn parts(&self) -> (&str, &str, MediaCommandKind) {
        match self {
            MediaCommand::PlayPause { identity, owner } => {
                (identity, owner, MediaCommandKind::PlayPause)
            }
            MediaCommand::Play { identity, owner } => (identity, owner, MediaCommandKind::Play),
            MediaCommand::Pause { identity, owner } => (identity, owner, MediaCommandKind::Pause),
            MediaCommand::Next { identity, owner } => (identity, owner, MediaCommandKind::Next),
            MediaCommand::Previous { identity, owner } => {
                (identity, owner, MediaCommandKind::Previous)
            }
            MediaCommand::Stop { identity, owner } => (identity, owner, MediaCommandKind::Stop),
            MediaCommand::SetPosition { identity, owner, .. } => {
                (identity, owner, MediaCommandKind::SetPosition)
            }
        }
    }
}

/// Identity of an MPRIS player: the part of its well-known bus name after
/// [`BUS_NAME_PREFIX`]. `None` for names that are not MPRIS players.
pub fn player_identity(bus_name: &str) -> Option<String> {
    bus_name
        .strip_prefix(BUS_NAME_PREFIX)
        .filter(|identity| !identity.is_empty())
        .map(|identity| identity.to_string())
}

/// Well-known bus name for an identity, validating D-Bus name elements
/// (`[A-Za-z0-9_]`, dot-separated, no leading digit, no empty elements).
/// `None` marks the identity unusable — commands to it fail fast, offline.
pub fn player_bus_name(identity: &str) -> Option<String> {
    if identity.is_empty() {
        return None;
    }
    for element in identity.split('.') {
        // D-Bus name rules (same charset zbus_names enforces): elements are
        // `[A-Za-z0-9_-]+` and never start with a digit. Anything else is
        // unusable and fails fast, offline.
        if element.is_empty() || element.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        if !element
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return None;
        }
    }
    Some(format!("{BUS_NAME_PREFIX}{identity}"))
}

/// What one session-bus signal means for us, mirroring `tray::SignalKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaSignalKind {
    PropertiesChanged,
    NameOwnerChanged,
    Seeked,
    Other,
}

fn classify_signal(interface: Option<&str>, member: Option<&str>) -> MediaSignalKind {
    match (interface, member) {
        (Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")) => {
            MediaSignalKind::PropertiesChanged
        }
        (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
            MediaSignalKind::NameOwnerChanged
        }
        (Some(PLAYER_INTERFACE), Some("Seeked")) => MediaSignalKind::Seeked,
        _ => MediaSignalKind::Other,
    }
}

/// Extract one deserializable signal argument (copy of `tray::signal_arg`).
fn signal_arg<T>(message: &zbus::Message) -> Option<T>
where
    T: zbus::zvariant::Type + serde::de::DeserializeOwned,
{
    message.body().deserialize::<T>().ok()
}

/// Cap a failure reason so a chatty player cannot flood events (mirrors the
/// audio backend's bounded reasons).
fn bounded_reason(reason: String) -> String {
    if reason.chars().count() <= REASON_LIMIT {
        return reason;
    }
    format!("{}…", reason.chars().take(REASON_LIMIT).collect::<String>())
}

/// Bounded exponential reconnect backoff (same semantics as `tray::Backoff`,
/// which stays private to that module).
struct Backoff {
    current: Duration,
    min: Duration,
    max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(Duration::from_millis(250), Duration::from_secs(8))
    }
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        let max = max.max(min);
        Self {
            current: min,
            min,
            max,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.current;
        self.current = delay.saturating_mul(2).min(self.max);
        delay
    }

    fn reset(&mut self) {
        self.current = self.min;
    }
}

/// Blocking MPRIS loop: connect, emit a snapshot, forward live events, and
/// reconnect with bounded backoff until the event receiver is gone. Meant to
/// be spawned in a `std::thread` by the parent.
pub fn watch(events: Sender<MediaEvent>) -> Result<()> {
    // Session-lifetime watcher (tray pattern): exits when the parent's
    // event receiver is gone. The owned-handle flow (spawn) adds
    // shutdown/drop cancellation on top.
    watch_at(events, None, &WatchControl::new(None))
}

/// [`watch`] with an explicit bus address and cancellation control; the
/// address string is the private-bus seam the tests use (never the real
/// session bus). Marks the control exited on every return path so the
/// owning side can observe actual termination.
fn watch_at(
    events: Sender<MediaEvent>,
    address: Option<&str>,
    control: &WatchControl,
) -> Result<()> {
    let result = watch_loop(events, address, control);
    control.exited.store(true, Ordering::SeqCst);
    result
}

fn watch_loop(
    events: Sender<MediaEvent>,
    address: Option<&str>,
    control: &WatchControl,
) -> Result<()> {
    let mut backoff = Backoff::default();
    loop {
        if control.is_cancelled() {
            return Ok(());
        }
        // Test seam (see `WatchControl::hold_startup`): parks the watcher
        // AFTER the cancellation checkpoint but BEFORE subscription, so a
        // shutdown whose wake pill was lost (no subscriber yet) becomes a
        // deterministic interleaving.
        #[cfg(test)]
        {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while control.hold_startup.load(Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        match watch_once(&events, address, &mut backoff, control) {
            Ok(End::Closed) => return Ok(()),
            Ok(End::Reconnect) => {
                // The signal queue ended: the bus connection is gone. The
                // last snapshot is stale — invalidate it before
                // reconnecting so the island cannot keep "playing" a song
                // nobody can play (BLOCK: disconnect invalidation).
                if !send(
                    &events,
                    control,
                    MediaEvent::Lost("session bus connection lost".into()),
                )? {
                    return Ok(());
                }
            }
            Err(err) => {
                eprintln!("oh-shell media: {err:#}");
                // A failed connection (daemon died, socket reset) leaves
                // every tracked player stale: invalidate before the
                // backoff/reconnect, same contract as the queue-end path.
                if !send(
                    &events,
                    control,
                    MediaEvent::Lost(bounded_reason(format!("{err:#}"))),
                )? {
                    return Ok(());
                }
            }
        }
        if control.is_cancelled() {
            return Ok(());
        }
        let delay = backoff.next_delay();
        eprintln!("oh-shell media: reconnecting in {delay:?}");
        // Chunked sleep: cancellation interrupts between slices instead of
        // after the whole delay.
        let mut remaining = delay;
        while remaining > Duration::ZERO {
            if control.is_cancelled() {
                return Ok(());
            }
            let step = remaining.min(BACKOFF_STEP);
            std::thread::sleep(step);
            remaining -= step;
        }
    }
}

enum End {
    /// Parent gone; stop quietly.
    Closed,
    /// Bus lost; reconnect.
    Reconnect,
}

fn watch_once(
    events: &Sender<MediaEvent>,
    address: Option<&str>,
    backoff: &mut Backoff,
    control: &WatchControl,
) -> Result<End> {
    let connection = connect_backend(address)?;
    let dbus = DBusProxy::new(&connection).context("create org.freedesktop.DBus proxy")?;

    // The match rule is installed BEFORE the snapshot (F11 risk: subscription
    // races): players acquired mid-snapshot are queued here instead of lost,
    // and the snapshot below deduplicates against this stream.
    let rule = MatchRule::builder().msg_type(Type::Signal).build();
    let mut signals = MessageIterator::for_match_rule(rule, &connection, Some(SIGNAL_QUEUE))
        .context("subscribe to session-bus signals")?;
    // A shutdown that landed before this subscription existed lost its wake
    // pill (no subscriber was there to receive it): check the flag now, right
    // after subscribing, so such a shutdown still terminates the watcher.
    if control.is_cancelled() {
        return Ok(End::Closed);
    }

    // A fresh connection owns fresh state: owners captured on the previous
    // one are dead and must never dispatch again.
    lock_map(&control.tracked).clear();

    // Snapshot of the players already on the bus. A player that cannot be
    // read YET (name claimed before interface export) is simply absent here;
    // its first signal triggers the sender-driven recovery below.
    let mut snapshot: Vec<PlayerState> = Vec::new();
    match dbus.list_names() {
        Ok(names) => {
            let mut identities: Vec<String> = names
                .iter()
                .filter_map(|name| player_identity(name.as_str()))
                .collect();
            identities.sort();
            identities.dedup();
            for identity in identities {
                match resolve_player(&connection, &identity) {
                    Ok(state) => snapshot.push(state),
                    Err(err) => {
                        eprintln!("oh-shell media: cannot resolve {identity}: {err:#}")
                    }
                }
            }
        }
        Err(err) => eprintln!("oh-shell media: cannot list session-bus names: {err:#}"),
    }
    backoff.reset();

    // Sorted so snapshots are deterministic (HashMap iteration order is
    // seeded per process) — the UI never sees arbitrary player order.
    snapshot.sort_by(|a, b| a.identity.cmp(&b.identity));
    {
        let mut tracked = lock_map(&control.tracked);
        for player in &snapshot {
            tracked.insert(player.identity.clone(), player.clone());
        }
    }
    let mut last_emitted: HashMap<String, PlayerState> = snapshot
        .iter()
        .map(|player| (player.identity.clone(), player.clone()))
        .collect();
    if !send(events, control, MediaEvent::Started(snapshot))? {
        return Ok(End::Closed);
    }

    loop {
        // Check BEFORE blocking: a shutdown landing after the previous
        // iteration (its pill may already have been consumed) must not park
        // the loop on the next wait. Any message that arrives afterwards —
        // including a fresh wake pill — ends the watcher here too.
        if control.is_cancelled() {
            return Ok(End::Closed);
        }
        let Some(message) = signals.next() else {
            break;
        };
        let message = message.context("read session-bus signal")?;
        let header = message.header();
        let kind = classify_signal(
            header.interface().map(|name| name.as_str()),
            header.member().map(|name| name.as_str()),
        );
        match kind {
            MediaSignalKind::NameOwnerChanged => {
                // Authenticate: only the bus itself announces lifecycle
                // changes; a spoofed broadcast from any other peer is noise.
                if header.sender().map(|name| name.as_str()) != Some("org.freedesktop.DBus") {
                    continue;
                }
                let Some((name, old_owner, new_owner)) =
                    signal_arg::<(String, String, String)>(&message)
                else {
                    continue;
                };
                let Some(identity) = player_identity(&name) else {
                    continue;
                };
                let captured =
                    lock_map(&control.tracked).get(&identity).map(|p| p.owner.clone());
                if new_owner.is_empty() {
                    // The departing owner must be the captured one: a
                    // snapshot-captured replacement survives a stale exit.
                    if captured.as_deref() == Some(old_owner.as_str()) {
                        lock_map(&control.tracked).remove(&identity);
                        last_emitted.remove(&identity);
                        if !send(events, control, MediaEvent::Removed(identity))? {
                            return Ok(End::Closed);
                        }
                    }
                } else {
                    // Stale queued lifecycle: a signal repeating the owner we
                    // already captured is a no-op, not a new transition.
                    if captured.as_deref() == Some(new_owner.as_str()) {
                        continue;
                    }
                    match resolve_player(&connection, &identity) {
                        Ok(state) => {
                            let fresh = captured.is_none();
                            let changed = last_emitted.get(&identity) != Some(&state);
                            // Seed the dedup baseline for NEW players too, so
                            // their first unchanged signal stays silent.
                            lock_map(&control.tracked)
                                .insert(identity.clone(), state.clone());
                            last_emitted.insert(identity.clone(), state.clone());
                            if fresh {
                                if !send(events, control, MediaEvent::Appeared(state))? {
                                    return Ok(End::Closed);
                                }
                            } else if changed {
                                if !send(events, control, MediaEvent::Updated(state))? {
                                    return Ok(End::Closed);
                                }
                            }
                        }
                        Err(err) => {
                            // The player may be gone before we could read it;
                            // a real restart re-acquires and re-adds it.
                            eprintln!("oh-shell media: cannot resolve {identity}: {err:#}");
                            if captured.is_some() {
                                lock_map(&control.tracked).remove(&identity);
                                last_emitted.remove(&identity);
                                if !send(events, control, MediaEvent::Removed(identity))? {
                                    return Ok(End::Closed);
                                }
                            }
                        }
                    }
                }
            }
            MediaSignalKind::PropertiesChanged => {
                // Only Player-interface updates matter; anything else on the
                // same path (root/desktop properties) is noise for T1.
                let Some((changed_interface, _changed, _invalidated)) =
                    signal_arg::<(String, HashMap<String, OwnedValue>, Vec<String>)>(&message)
                else {
                    continue;
                };
                if changed_interface != PLAYER_INTERFACE {
                    continue;
                }
                // Correlate by sender: only the owner we resolved may update
                // this player (F11 risk: stale-owner effects). Data from any
                // other connection — an old owner's in-flight signal after a
                // transfer — is dropped here.
                let Some(sender) = header.sender().map(|name| name.as_str().to_string()) else {
                    continue;
                };
                let identities = identities_for_owner(&lock_map(&control.tracked), &sender);
                if identities.is_empty() {
                    // Reactive recovery: an untracked sender may be a player
                    // exported after its name; unknown ones drop.
                    match resolve_sender(&connection, &dbus, &sender) {
                        Ok(state) => {
                            lock_map(&control.tracked)
                                .insert(state.identity.clone(), state.clone());
                            last_emitted.insert(state.identity.clone(), state.clone());
                            if !send(events, control, MediaEvent::Appeared(state))? {
                                return Ok(End::Closed);
                            }
                        }
                        Err(_) => continue,
                    }
                    continue;
                }
                let Ok(props) = read_properties(&connection, &sender) else {
                    // Unreadable right now; keep the last good state — the
                    // name-vanish signal will remove the player if it died.
                    continue;
                };
                for identity in identities {
                    let state = PlayerState::from_properties(&identity, &sender, &props);
                    let changed = last_emitted.get(&identity) != Some(&state);
                    lock_map(&control.tracked).insert(identity.clone(), state.clone());
                    if changed {
                        last_emitted.insert(identity.clone(), state.clone());
                        if !send(events, control, MediaEvent::Updated(state))? {
                            return Ok(End::Closed);
                        }
                    }
                }
            }
            MediaSignalKind::Seeked => {
                // Same sender correlation as PropertiesChanged: every identity
                // of the seeking owner updates, in sorted order.
                let Some(sender) = header.sender().map(|name| name.as_str().to_string()) else {
                    continue;
                };
                let identities = identities_for_owner(&lock_map(&control.tracked), &sender);
                let Some(position_micros) =
                    signal_arg::<i64>(&message).and_then(|position| u64::try_from(position).ok())
                else {
                    continue;
                };
                for identity in identities {
                    if let Some(player) = lock_map(&control.tracked).get_mut(&identity) {
                        player.position_micros = Some(position_micros);
                    }
                    if !send(
                        events,
                        control,
                        MediaEvent::Seeked {
                            identity,
                            position_micros,
                        },
                    )? {
                        return Ok(End::Closed);
                    }
                }
            }
            MediaSignalKind::Other => {}
        }
    }
    // The signal queue ended without an error: the bus connection is gone.
    Ok(End::Reconnect)
}

/// Every tracked identity of `owner`, sorted (one connection may own several).
fn identities_for_owner(tracked: &HashMap<String, PlayerState>, owner: &str) -> Vec<String> {
    let mut identities: Vec<String> = tracked
        .values()
        .filter(|player| player.owner == owner)
        .map(|player| player.identity.clone())
        .collect();
    identities.sort();
    identities
}

/// Recover an untracked sender: find the MPRIS name it owns and read its
/// state. Used when a player's first signal arrives before it was ever
/// resolvable (interface exported after its name). Bounded by one ListNames
/// plus one owner resolution per candidate — no timers, no polling.
fn resolve_sender(
    connection: &zbus::blocking::Connection,
    dbus: &DBusProxy<'_>,
    sender: &str,
) -> Result<PlayerState> {
    for name in dbus.list_names().context("list session-bus names")? {
        let Some(identity) = player_identity(name.as_str()) else {
            continue;
        };
        if name_owner(connection, name.as_str()).ok().as_deref() == Some(sender) {
            return resolve_player(connection, &identity);
        }
    }
    anyhow::bail!("no MPRIS player name is owned by {sender}")
}

/// Connect to the bus with a bounded per-call timeout.
fn connect_backend(address: Option<&str>) -> Result<zbus::blocking::Connection> {
    let builder = match address {
        Some(address) => ConnectionBuilder::address(address).context("parse the bus address")?,
        None => ConnectionBuilder::session().context("read the session bus address")?,
    };
    // Bounded method calls everywhere (F11 risk: unbounded waits): a wedged
    // player or a dying bus fails the call instead of hanging the backend.
    builder
        .method_timeout(METHOD_TIMEOUT)
        .build()
        .context("connect to the session bus")
}

/// Resolve one tracked player: owner of its well-known name plus a full
/// property read.
fn resolve_player(connection: &zbus::blocking::Connection, identity: &str) -> Result<PlayerState> {
    let bus_name = player_bus_name(identity).context("invalid MPRIS bus name")?;
    let owner = name_owner(connection, &bus_name)
        .with_context(|| format!("resolve the owner of {bus_name}"))?;
    let props = read_properties(connection, &owner)
        .with_context(|| format!("read properties of {bus_name}"))?;
    Ok(PlayerState::from_properties(identity, &owner, &props))
}

/// Read all properties of the MPRIS player owned by `owner` (a unique bus
/// name, so reads are addressed exactly and cannot land on a successor).
fn read_properties(
    connection: &zbus::blocking::Connection,
    owner: &str,
) -> Result<HashMap<String, OwnedValue>> {
    let reply = connection
        .call_method(
            Some(owner),
            PLAYER_PATH,
            Some(PROPERTIES_INTERFACE),
            "GetAll",
            &(PLAYER_INTERFACE,),
        )
        .with_context(|| format!("GetAll on {owner}{PLAYER_PATH}"))?;
    reply
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .context("deserialize MPRIS player properties")
}

/// Unique bus name owning `service` (copy of `tray`'s resolver).
fn name_owner(connection: &zbus::blocking::Connection, service: &str) -> Result<String> {
    if service.starts_with(':') {
        return Ok(service.to_string());
    }
    let dbus = DBusProxy::new(connection).context("create org.freedesktop.DBus proxy")?;
    let name =
        zbus::names::BusName::try_from(service).with_context(|| format!("invalid bus name {service}"))?;
    let owner = dbus
        .get_name_owner(name)
        .with_context(|| format!("resolve owner of {service}"))?;
    Ok(owner.to_string())
}

/// Push one event; `false` means the parent is gone and the backend stops.
/// Receiver loss propagates cancellation to the whole backend, including the
/// command worker.
fn send(events: &Sender<MediaEvent>, control: &WatchControl, event: MediaEvent) -> Result<bool> {
    match events.send(event) {
        Ok(()) => Ok(true),
        Err(_) => {
            control.cancel();
            Ok(false)
        }
    }
}

/// Owning, non-Clone handle to a running media backend, mirroring
/// [`audio::AudioHandle`]: ownership is the cleanup contract.
pub struct MediaHandle {
    sender: CommandSender<MediaCommand>,
    control: Arc<WatchControl>,
}

impl MediaHandle {
    /// Enqueues a command without blocking on bus work. `false` means the
    /// command channel is closed (backend stopped); an accepted command may
    /// still fail on the bus, surfacing as [`MediaEvent::CommandFailed`].
    pub fn send(&self, command: MediaCommand) -> bool {
        self.sender.send(command).is_ok()
    }

    /// The unified stop path: cancels the watcher (waking it even when idle)
    /// and closes the command channel. Never blocks the caller: the flag is
    /// atomic and the wake pill is emitted from a detached helper, so a
    /// wedged or missing bus cannot stall the UI.
    pub fn shutdown(self) {
        cancel_and_wake_detached(&self.control);
    }
}

impl Drop for MediaHandle {
    fn drop(&mut self) {
        // Ownership is the cleanup contract: dropping the handle terminates
        // the watcher even when it is idle, like `shutdown()` does.
        cancel_and_wake_detached(&self.control);
    }
}

/// Spawns the media backend and returns the owning command handle for the
/// UI. Events arrive on the calloop channel; the backend stops on
/// `shutdown()`, on handle drop, or when the event receiver is dropped at its
/// next emission.
pub fn spawn(events: Sender<MediaEvent>) -> MediaHandle {
    spawn_at(events, None).0
}

/// [`spawn`] with an explicit bus address: the private-bus test seam. Also
/// returns the shared control so tests can observe watcher termination and
/// (regressions) the captured owner bindings.
fn spawn_at(events: Sender<MediaEvent>, address: Option<String>) -> (MediaHandle, Arc<WatchControl>) {
    let control = WatchControl::new(address.clone());
    let (commands, receiver) = std::sync::mpsc::channel();
    let watch_control = Arc::clone(&control);
    let watch_events = events.clone();
    let watch_address = address.clone();
    std::thread::Builder::new()
        .name("oh-shell-media-watch".into())
        .spawn(move || {
            if let Err(err) = watch_at(watch_events, watch_address.as_deref(), &watch_control) {
                eprintln!("oh-shell media: {err:#}");
            }
        })
        .expect("spawn media watch thread");
    let command_control = Arc::clone(&control);
    std::thread::Builder::new()
        .name("oh-shell-media".into())
        .spawn(move || {
            if let Err(err) = serve(events, receiver, address.as_deref(), &command_control) {
                eprintln!("oh-shell media: {err:#}");
            }
        })
        .expect("spawn media backend thread");
    (MediaHandle { sender: commands, control: Arc::clone(&control) }, control)
}

/// Command worker: one lazily rebuilt bus connection, one bounded call per
/// command, `CommandFailed` on any error. Rebuilt from scratch when a call
/// fails so a dead bus cannot poison later commands.
fn serve(
    events: Sender<MediaEvent>,
    commands: Receiver<MediaCommand>,
    address: Option<&str>,
    control: &WatchControl,
) -> Result<()> {
    // One lazily (re)built command connection, mirroring main's bus-slot
    // pattern: a failed call drops the slot so the next command rebuilds it
    // instead of inheriting a dead connection.
    let mut connection: Option<zbus::blocking::Connection> = None;
    loop {
        // Cancellation (shutdown/drop, or a lost event receiver) terminates
        // the worker and DISCARDS still-queued commands: playback must not
        // change after termination, and dropping the last sender alone
        // would only drain the buffer.
        if control.is_cancelled() {
            return Ok(());
        }
        let Ok(command) = commands.recv() else {
            return Ok(()); // Channel closed (handle dropped): nothing pending.
        };
        if control.is_cancelled() {
            return Ok(());
        }
        let (identity, owner, kind) = command.parts();
        let Some(bus_name) = player_bus_name(identity) else {
            command_failed(&events, control, identity, kind, "invalid MPRIS identity".to_string());
            continue;
        };
        if connection.is_none() {
            match connect_backend(address) {
                Ok(built) => connection = Some(built),
                Err(err) => {
                    command_failed(&events, control, identity, kind, bounded_reason(format!("{err:#}")));
                    continue;
                }
            }
        }
        let backend = connection.as_ref().expect("connection built above");
        // The carried owner is IMMUTABLE — never rebound to whoever owns the
        // name now, and never taken from the watcher's refreshed tracking.
        // Reject stale dispatch BEFORE sending: the owner the user clicked
        // must STILL own the well-known name; a replacement that acquired it
        // earlier (even before this command was enqueued) must not receive
        // the click, and a vanished player fails here too.
        match name_owner(backend, &bus_name) {
            Ok(current) if current == owner => {}
            Ok(current) => {
                command_failed(
                    &events,
                    control,
                    identity,
                    kind,
                    format!("player replaced: {bus_name} is now owned by {current}"),
                );
                continue;
            }
            Err(err) => {
                connection = None;
                command_failed(&events, control, identity, kind, bounded_reason(format!("{err:#}")));
                continue;
            }
        }
        // The owner lookup above blocked on the bus: a cancellation that
        // landed during it must abort the dispatch.
        if control.is_cancelled() {
            return Ok(());
        }
        let outcome = match &command {
            MediaCommand::SetPosition { track_id, position_micros, .. } => {
                set_position(backend, owner, track_id, *position_micros)
            }
            _ => command_call(backend, owner, kind),
        };
        match outcome {
            Ok(()) => {
                // One rule: the controls always reflect the CURRENT state
                // of the current player after every change. Players do not
                // always emit a PropertiesChanged for a capability that
                // moved across a track change (CanGoNext momentarily false
                // and never signalled true again is the observed case), so
                // after a successful command the backend re-reads the
                // player once and publishes the result. The UI's next frame
                // re-derives every button from it.
                refresh_after_command(&events, control, backend, identity, owner, kind);
            }
            Err(err) => {
                connection = None;
                command_failed(&events, control, identity, kind, bounded_reason(format!("{err:#}")));
            }
        }
    }
}

/// How long the command worker lets a player settle before the
/// convergence read: long enough for a track switch to finish, short
/// enough that queued presses stay responsive.
const REFRESH_SETTLE: Duration = Duration::from_millis(200);

/// Re-reads the commanded player and publishes the fresh state. Bounded and
/// best-effort: a failed read leaves the last good state in place (the
/// watcher's next signal will retry), and it never reports CommandFailed.
fn refresh_after_command(
    events: &Sender<MediaEvent>,
    control: &WatchControl,
    connection: &zbus::blocking::Connection,
    identity: &str,
    owner: &str,
    kind: MediaCommandKind,
) {
    // A seek already has its mandated Seeked signal and a re-read could
    // race the player's asynchronous position update (a visible jump
    // back), so only transport commands converge here.
    if kind == MediaCommandKind::SetPosition {
        return;
    }
    std::thread::sleep(REFRESH_SETTLE);
    if control.is_cancelled() {
        return;
    }
    let Ok(props) = read_properties(connection, owner) else {
        return;
    };
    let state = PlayerState::from_properties(identity, owner, &props);
    let _ = events.send(MediaEvent::Updated(state));
}

/// Seek one player: MPRIS `SetPosition(TrackId, Position)`. The destination
/// is the command's captured owner, like every transport call.
fn set_position(
    connection: &zbus::blocking::Connection,
    captured_owner: &str,
    track_id: &str,
    position_micros: u64,
) -> Result<()> {
    let proxy =
        zbus::blocking::Proxy::new(connection, captured_owner, PLAYER_PATH, PLAYER_INTERFACE)
            .with_context(|| format!("create the MPRIS proxy for {captured_owner}"))?;
    let track = zbus::zvariant::ObjectPath::try_from(track_id)
        .with_context(|| format!("invalid MPRIS track id {track_id}"))?;
    let position = i64::try_from(position_micros).context("position out of range")?;
    proxy
        .call::<_, _, ()>("SetPosition", &(track, position))
        .with_context(|| format!("call SetPosition on {captured_owner}"))
}

/// Execute one transport command against the player's CAPTURED owner. The
/// destination is the unique bus name resolved when the player was tracked,
/// so a replacement that acquired the well-known name later can never
/// receive this command — a vanished owner simply fails the call (bounded by
/// the connection's method timeout) and surfaces as CommandFailed.
fn command_call(
    connection: &zbus::blocking::Connection,
    captured_owner: &str,
    kind: MediaCommandKind,
) -> Result<()> {
    let proxy =
        zbus::blocking::Proxy::new(connection, captured_owner, PLAYER_PATH, PLAYER_INTERFACE)
            .with_context(|| format!("create the MPRIS proxy for {captured_owner}"))?;
    // Execute and WAIT for the reply: a vanished player fails the call here
    // (bounded by `method_timeout`) — fire-and-forget would silently swallow
    // the bus error reply.
    proxy
        .call::<_, _, ()>(kind.method_name(), &())
        .with_context(|| format!("call {} on {captured_owner}", kind.method_name()))
}

/// Report a failed command as an event, never as a panic. When the event
/// receiver is gone, propagate cancellation to THIS worker: nothing observes
/// playback anymore, so further queued commands must not execute.
fn command_failed(
    events: &Sender<MediaEvent>,
    control: &WatchControl,
    identity: &str,
    kind: MediaCommandKind,
    reason: String,
) {
    if events
        .send(MediaEvent::CommandFailed {
            identity: bounded_reason(identity.to_string()),
            command: kind,
            reason,
        })
        .is_err()
    {
        control.cancel();
    }


}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command as Process, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Instant;

    use calloop::channel::{channel, Channel};
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::Value;

    use super::*;

    /// How long an integration test waits for one expected event before
    /// failing with what it saw so far.
    const EVENT_TIMEOUT: Duration = Duration::from_secs(3);

    fn owned(value: Value) -> OwnedValue {
        OwnedValue::try_from(value).expect("owned value")
    }

    /// An `a{sv}` literal for property/metadata maps.
    fn sv(pairs: &[(&str, Value)]) -> HashMap<String, OwnedValue> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), owned(value.clone())))
            .collect()
    }

    fn string_map(pairs: &[(&str, &str)]) -> HashMap<String, OwnedValue> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), owned(Value::from(*value))))
            .collect()
    }

    // ------------------------------------------------------------------
    // Pure state tests (no bus).
    // ------------------------------------------------------------------

    #[test]
    fn bus_names_round_trip_to_identities() {
        assert_eq!(
            player_identity("org.mpris.MediaPlayer2.spotify").as_deref(),
            Some("spotify")
        );
        // Instance suffixes are part of the identity.
        assert_eq!(
            player_identity("org.mpris.MediaPlayer2.chromium.instance918").as_deref(),
            Some("chromium.instance918")
        );
        assert_eq!(player_identity("org.kde.StatusNotifierWatcher"), None);
        assert_eq!(player_identity("org.mpris.MediaPlayer2."), None);
        assert_eq!(player_identity("org.mpris.MediaPlayer2"), None);

        assert_eq!(
            player_bus_name("spotify").as_deref(),
            Some("org.mpris.MediaPlayer2.spotify")
        );
        assert_eq!(player_bus_name(""), None);
        assert_eq!(player_bus_name("spa ce"), None);
        assert_eq!(player_bus_name(".spotify"), None);
        assert_eq!(player_bus_name("spotify."), None);
        assert_eq!(player_bus_name("9spotify"), None);
        assert_eq!(player_bus_name("spotify..x"), None);
        // Hyphens are valid D-Bus name characters (zbus_names allows
        // `[A-Za-z0-9_-]`, including a leading hyphen) and real players use
        // them; rejecting them locks out whole players.
        assert_eq!(
            player_bus_name("good-vibes").as_deref(),
            Some("org.mpris.MediaPlayer2.good-vibes")
        );
        assert_eq!(
            player_bus_name("some-player_2").as_deref(),
            Some("org.mpris.MediaPlayer2.some-player_2")
        );
        assert_eq!(player_bus_name("-leading").is_some(), true);
        // Round trip: identity from the bus name rebuilds the same name.
        let identity = player_identity("org.mpris.MediaPlayer2.vlc").expect("identity");
        assert_eq!(
            player_bus_name(&identity).as_deref(),
            Some("org.mpris.MediaPlayer2.vlc")
        );
    }

    #[test]
    fn playback_status_strings_are_typed() {
        assert_eq!(PlaybackStatus::parse("Playing"), PlaybackStatus::Playing);
        assert_eq!(PlaybackStatus::parse("Paused"), PlaybackStatus::Paused);
        assert_eq!(PlaybackStatus::parse("Stopped"), PlaybackStatus::Stopped);
        assert_eq!(PlaybackStatus::parse("Whatever"), PlaybackStatus::Unknown);
    }

    #[test]
    fn metadata_extracts_fields_and_degrades() {
        let full = sv(&[
            ("xesam:title", Value::from("Song B")),
            (
                "xesam:artist",
                Value::from(vec!["A".to_string(), "B".to_string()]),
            ),
            ("xesam:album", Value::from("Album")),
            ("mpris:artUrl", Value::from("https://example.com/cover.jpg")),
            ("mpris:length", Value::from(240_000_000i64)),
            ("mpris:trackid", Value::from("/dev/null")),
        ]);
        let meta = TrackMeta::from_metadata(&full);
        assert_eq!(meta.title, "Song B");
        assert_eq!(meta.artists, vec!["A", "B"]);
        assert_eq!(meta.album, "Album");
        assert_eq!(meta.art_url, "https://example.com/cover.jpg");
        assert_eq!(meta.length_micros, Some(240_000_000));

        // Some players type `xesam:artist` as a single string.
        let solo = string_map(&[("xesam:artist", "Solo")]);
        let meta = TrackMeta::from_metadata(&solo);
        assert_eq!(meta.artists, vec!["Solo"]);

        // Missing and wrongly typed fields degrade instead of failing.
        let mut degraded = string_map(&[("xesam:title", "kept")]);
        degraded.insert("mpris:length".to_string(), owned(Value::from(-5i64)));
        degraded.insert("xesam:album".to_string(), owned(Value::from(42i64)));
        let meta = TrackMeta::from_metadata(&degraded);
        assert_eq!(meta.title, "kept");
        assert_eq!(meta.album, "");
        assert_eq!(meta.length_micros, None);

        let meta = TrackMeta::from_metadata(&HashMap::new());
        assert_eq!(meta, TrackMeta::default());
    }

    #[test]
    fn player_state_from_properties_maps_status_capabilities_and_position() {
        let mut props = string_map(&[("PlaybackStatus", "Paused")]);
        props.insert("CanPlay".to_string(), owned(Value::from(true)));
        props.insert("CanPause".to_string(), owned(Value::from(true)));
        props.insert("CanGoNext".to_string(), owned(Value::from(false)));
        props.insert("CanGoPrevious".to_string(), owned(Value::from(true)));
        props.insert("Position".to_string(), owned(Value::from(1_250_000i64)));
        let state = PlayerState::from_properties("amberol", ":1.42", &props);
        assert_eq!(state.identity, "amberol");
        assert_eq!(state.bus_name, "org.mpris.MediaPlayer2.amberol");
        assert_eq!(state.owner, ":1.42");
        assert_eq!(state.status, PlaybackStatus::Paused);
        assert!(state.paused());
        assert!(!state.is_playing());
        assert!(state.can_play);
        assert!(state.can_pause);
        assert!(!state.can_go_next);
        assert!(state.can_go_previous);
        assert_eq!(state.position_micros, Some(1_250_000));

        // An empty map degrades: unknown status, no capabilities, no position.
        let empty = PlayerState::from_properties("x", ":1.1", &HashMap::new());
        assert_eq!(empty.status, PlaybackStatus::Unknown);
        assert!(!empty.paused());
        assert!(!empty.can_play);
        assert_eq!(empty.position_micros, None);
    }

    #[test]
    fn positions_advance_only_while_playing_and_never_past_the_length() {
        let mut playing = PlayerState {
            identity: "a".into(),
            status: PlaybackStatus::Playing,
            track: TrackMeta { length_micros: Some(5_000), ..Default::default() },
            position_micros: Some(1_000),
            ..Default::default()
        };
        let paused = PlayerState {
            identity: "b".into(),
            status: PlaybackStatus::Paused,
            position_micros: Some(1_000),
            ..Default::default()
        };
        let mut players = vec![playing.clone(), paused.clone()];
        assert!(advance_positions(&mut players, 500));
        assert_eq!(players[0].position_micros, Some(1_500));
        assert_eq!(players[1].position_micros, Some(1_000), "paused stays put");
        // Capped at the declared length, and no motion past it.
        assert!(advance_positions(&mut players, 10_000));
        assert_eq!(players[0].position_micros, Some(5_000));
        assert!(!advance_positions(&mut players, 500));
        // A player that declares no position never gets an invented one.
        playing.position_micros = None;
        let mut unknown = vec![playing];
        assert!(!advance_positions(&mut unknown, 500));
        assert_eq!(unknown[0].position_micros, None);
    }

    #[test]
    fn artwork_source_borrows_from_the_same_playback_only() {
        let displayed = PlayerState {
            identity: "brave".into(),
            status: PlaybackStatus::Playing,
            track: TrackMeta { length_micros: Some(240_000_000), ..Default::default() },
            ..Default::default()
        };
        let twin = PlayerState {
            identity: "plasma".into(),
            status: PlaybackStatus::Playing,
            track: TrackMeta {
                length_micros: Some(240_000_000),
                art_url: "file:///tmp/cover.jpg".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        // Brave exposes no art; the identical playback's player does.
        assert_eq!(
            artwork_source(&[displayed.clone(), twin.clone()], &displayed),
            Some("file:///tmp/cover.jpg")
        );
        // A different length is a different playback: never borrowed.
        let mut other = twin.clone();
        other.track.length_micros = Some(1);
        assert_eq!(artwork_source(&[displayed.clone(), other], &displayed), None);
        // A different status is not the same playback either.
        let mut paused = twin;
        paused.status = PlaybackStatus::Paused;
        assert_eq!(artwork_source(&[displayed.clone(), paused], &displayed), None);
        // The player's own art always wins.
        let mut own = displayed.clone();
        own.track.art_url = "https://cdn.example/own.png".into();
        assert_eq!(artwork_source(&[own.clone(), displayed], &own), Some("https://cdn.example/own.png"));
    }

    #[test]
    fn signals_are_classified() {
        assert_eq!(
            classify_signal(Some(PROPERTIES_INTERFACE), Some("PropertiesChanged")),
            MediaSignalKind::PropertiesChanged
        );
        assert_eq!(
            classify_signal(Some("org.freedesktop.DBus"), Some("NameOwnerChanged")),
            MediaSignalKind::NameOwnerChanged
        );
        assert_eq!(
            classify_signal(Some(PLAYER_INTERFACE), Some("Seeked")),
            MediaSignalKind::Seeked
        );
        assert_eq!(
            classify_signal(Some(PLAYER_INTERFACE), Some("SomethingElse")),
            MediaSignalKind::Other
        );
        assert_eq!(classify_signal(None, None), MediaSignalKind::Other);
    }

    #[test]
    fn backoff_is_bounded_and_resets() {
        let mut backoff = Backoff::default();
        let mut previous = Duration::ZERO;
        for _ in 0..12 {
            let delay = backoff.next_delay();
            assert!(delay >= previous || delay == Duration::from_millis(250));
            assert!(delay <= Duration::from_secs(8), "backoff must stay bounded");
            previous = delay;
        }
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(250));
    }

    #[test]
    fn failure_reasons_are_bounded() {
        let long: String = "x".repeat(REASON_LIMIT * 4);
        let capped = bounded_reason(long);
        assert!(capped.chars().count() <= REASON_LIMIT + 1);
        assert!(capped.starts_with('x'));
        assert_eq!(bounded_reason("short".to_string()), "short");
    }

    // ------------------------------------------------------------------
    // Private-bus integration harness: one dbus-daemon per test, fake
    // MPRIS players served on it. Nothing here ever touches the real
    // session bus or real players.
    // ------------------------------------------------------------------

    static NEXT_BUS: AtomicU64 = AtomicU64::new(1);

    struct TestBus {
        address: String,
        child: Child,
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl TestBus {
        /// Kills the daemon mid-test (Drop still reaps): simulates the
        /// session bus dying under a running backend.
        fn crash(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Spawn a private session bus and return its full address. The daemon
    /// prints the address (with its guid) once the socket is listening, the
    /// same handshake `dbus-launch` relies on.
    fn spawn_private_bus() -> TestBus {
        let uniq = format!(
            "oh-shell-media-test-{}-{}",
            std::process::id(),
            NEXT_BUS.fetch_add(1, Ordering::SeqCst)
        );
        let mut child = Process::new("dbus-daemon")
            .arg("--session")
            .arg(format!("--address=unix:abstract={uniq}"))
            .arg("--print-address=1")
            .arg("--nopidfile")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let stdout = child.stdout.take().expect("dbus-daemon stdout");
        let mut address = String::new();
        BufRead::read_line(&mut BufReader::new(stdout), &mut address)
            .expect("read the private bus address");
        let address = address.trim().to_string();
        assert!(
            address.starts_with("unix:abstract="),
            "dbus-daemon printed no address: {address:?}"
        );
        TestBus { address, child }
    }

    #[derive(Debug)]
    struct FakePlayerState {
        status: PlaybackStatus,
        calls: Vec<MediaCommandKind>,
        position: i64,
        getter_parks: u64,
        can_go_next: bool,
        last_track_id: Option<String>,
        /// When set, a command mutates state without emitting
        /// PropertiesChanged (the incomplete-signal player).
        silent: bool,
    }

    impl FakePlayerState {
        fn new(status: PlaybackStatus) -> Self {
            Self {
                status,
                calls: Vec::new(),
                position: 0,
                getter_parks: 0,
                can_go_next: true,
                last_track_id: None,
                silent: false,
            }
        }
    }

    fn fake_lock(state: &Arc<Mutex<FakePlayerState>>) -> MutexGuard<'_, FakePlayerState> {
        state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Fake MPRIS player served on the private bus: mutating methods flip
    /// `PlaybackStatus`, record the call, and emit `PropertiesChanged` like
    /// a real player. `hold` parks a handler so the worker stays held on its
    /// reply. The emitter is injected per call: a stored connection would
    /// cycle with the object server past `hard_drop`.
    struct FakePlayer {
        state: Arc<Mutex<FakePlayerState>>,
        hold: Arc<AtomicBool>,
    }

    impl FakePlayer {
        async fn apply(&self, kind: MediaCommandKind, emitter: &SignalEmitter<'_>) {
            let status = {
                let mut state = fake_lock(&self.state);
                state.calls.push(kind);
                state.status = match kind {
                    MediaCommandKind::Play => PlaybackStatus::Playing,
                    MediaCommandKind::Pause => PlaybackStatus::Paused,
                    MediaCommandKind::Stop => PlaybackStatus::Stopped,
                    MediaCommandKind::PlayPause => {
                        if state.status == PlaybackStatus::Playing {
                            PlaybackStatus::Paused
                        } else {
                            PlaybackStatus::Playing
                        }
                    }
                    MediaCommandKind::Next | MediaCommandKind::Previous => state.status,
                    MediaCommandKind::SetPosition => state.status,
                };
                state.status
            };
            if fake_lock(&self.state).silent {
                return;
            }
            // Test-only hold: keep the D-Bus reply (and therefore the command
            // worker) pending until released. Bounded below METHOD_TIMEOUT so
            // the worker unblocks even if the test forgets to release.
            let deadline = std::time::Instant::now() + Duration::from_millis(1500);
            while self.hold.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.emit_status(status, emitter).await;
        }

        async fn emit_status(&self, status: PlaybackStatus, emitter: &SignalEmitter<'_>) {
            let mut changed = HashMap::new();
            changed.insert(
                "PlaybackStatus".to_string(),
                owned(Value::from(status.as_str())),
            );
            if let Err(err) = emitter
                .emit(
                    PROPERTIES_INTERFACE,
                    "PropertiesChanged",
                    &(PLAYER_INTERFACE, changed, Vec::<String>::new()),
                )
                .await
            {
                eprintln!("oh-shell media test: fake player emit failed: {err}");
            }
        }
    }

    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl FakePlayer {
        async fn play(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) {
            self.apply(MediaCommandKind::Play, &emitter).await;
        }

        async fn pause(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) {
            self.apply(MediaCommandKind::Pause, &emitter).await;
        }

        async fn play_pause(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) {
            self.apply(MediaCommandKind::PlayPause, &emitter).await;
        }

        async fn next(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) {
            self.apply(MediaCommandKind::Next, &emitter).await;
        }

        async fn previous(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) {
            self.apply(MediaCommandKind::Previous, &emitter).await;
        }

        async fn stop(
            &self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) {
            self.apply(MediaCommandKind::Stop, &emitter).await;
        }

        async fn set_position(&self, track_id: zbus::zvariant::ObjectPath<'_>, position: i64) {
            let mut state = fake_lock(&self.state);
            state.calls.push(MediaCommandKind::SetPosition);
            state.position = position;
            state.last_track_id = Some(track_id.to_string());
        }

        #[zbus(property)]
        fn playback_status(&self) -> String {
            fake_lock(&self.state).getter_parks += 1;
            // Test-only hold: parks the snapshot GetAll mid-resolve.
            let deadline = std::time::Instant::now() + Duration::from_millis(1500);
            while self.hold.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            fake_lock(&self.state).status.as_str().to_string()
        }

        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, OwnedValue> {
            sv(&[
                ("xesam:title", Value::from("Fake Song")),
                ("xesam:artist", Value::from(vec!["Fake Artist".to_string()])),
                ("mpris:artUrl", Value::from("https://example.com/cover.jpg")),
                ("mpris:length", Value::from(240_000_000i64)),
                (
                    "mpris:trackid",
                    Value::from(zbus::zvariant::ObjectPath::try_from(
                        "/org/mpris/MediaPlayer2/Track/1",
                    )
                    .expect("static track id")),
                ),
            ])
        }

        #[zbus(property)]
        fn position(&self) -> i64 {
            fake_lock(&self.state).position
        }

        #[zbus(property)]
        fn can_play(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_pause(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_go_next(&self) -> bool {
            fake_lock(&self.state).can_go_next
        }

        #[zbus(property)]
        fn can_go_previous(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn can_seek(&self) -> bool {
            true
        }
    }

    /// Owning guard for one fake player: holds the bus connection serving it
    /// and releases the well-known name on drop.
    struct FakeGuard {
        connection: Option<zbus::blocking::Connection>,
        state: Arc<Mutex<FakePlayerState>>,
        hold: Arc<AtomicBool>,
        name: String,
        /// Whether the MPRIS interface object is exported on the path.
        served: bool,
    }

    impl Drop for FakeGuard {
        fn drop(&mut self) {
            // A `hard_drop`-consumed guard has no connection left; releasing
            // through the wedged connection would block, so skip it there.
            if let Some(connection) = &self.connection {
                if let Ok(dbus) = DBusProxy::new(connection) {
                    if let Ok(name) = zbus::names::WellKnownName::try_from(self.name.as_str()) {
                        let _ = dbus.release_name(name);
                    }
                }
            }
        }
    }

    impl FakeGuard {
        fn identity(&self) -> String {
            player_identity(&self.name).expect("fake identity")
        }

        /// The unique bus name this fake's connection owns (the owner the
        /// watcher must have captured for it).
        fn owner(&self) -> String {
            self.connection
                .as_ref()
                .expect("fake connection alive")
                .unique_name()
                .expect("fake connection unique name")
                .to_string()
        }

        /// Arm the hold gate: the next dispatched method parks until
        /// `release_hold`, holding the command worker on its pending reply.
        fn arm_hold(&self) {
            self.hold.store(true, Ordering::SeqCst);
        }

        /// Release the hold gate.
        fn release_hold(&self) {
            self.hold.store(false, Ordering::SeqCst);
        }

        fn getter_parks(&self) -> u64 {
            fake_lock(&self.state).getter_parks
        }

        /// Claim a second MPRIS name on the same connection.
        fn claim_extra_name(&self, identity: &str) {
            let name = player_bus_name(identity).expect("valid extra fake identity");
            let connection = self.connection.as_ref().expect("fake connection alive");
            connection
                .request_name_with_flags(name.as_str(), zbus::fdo::RequestNameFlags::DoNotQueue.into())
                .expect("claim extra fake name");
        }

        /// Drop the connection WITHOUT the graceful name release: the daemon
        /// sees EOF and announces the loss while the (wedged) connection
        /// cannot process anything anymore.
        fn hard_drop(mut self) {
            self.connection = None;
        }

        fn calls(&self) -> Vec<MediaCommandKind> {
            fake_lock(&self.state).calls.clone()
        }

        /// Release the well-known name while keeping the connection (and its
        /// unique name) alive — the front half of a player replacement.
        fn release_name(&self) {
            let connection = self.connection.as_ref().expect("fake connection alive");
            if let Ok(dbus) = DBusProxy::new(connection) {
                if let Ok(name) = zbus::names::WellKnownName::try_from(self.name.as_str()) {
                    dbus.release_name(name).expect("release fake name");
                }
            }
        }

        /// Export the MPRIS interface object on the path (simulates a player
        /// finishing its startup after having claimed its name).
        fn attach_interface(&self) {
            let connection = self.connection.as_ref().expect("fake connection alive");
            let player = FakePlayer {
                state: Arc::clone(&self.state),
                hold: Arc::clone(&self.hold),
            };
            connection
                .object_server()
                .at(PLAYER_PATH, player)
                .expect("serve fake player interface");
        }

        /// Emit `PropertiesChanged` from the test thread (outside any
        /// dispatch, so the blocking API is safe here).
        fn emit_changed(&self, title: &str) {
            let changed = string_map(&[("xesam:title", title)]);
            let connection = self.connection.as_ref().expect("fake connection alive");
            connection
                .emit_signal(
                    None::<&str>,
                    PLAYER_PATH,
                    PROPERTIES_INTERFACE,
                    "PropertiesChanged",
                    &(PLAYER_INTERFACE, changed, Vec::<String>::new()),
                )
                .expect("emit PropertiesChanged");
        }

        /// Emit the MPRIS `Seeked` signal from the test thread.
        fn emit_seeked(&self, position_micros: i64) {
            let connection = self.connection.as_ref().expect("fake connection alive");
            connection
                .emit_signal(None::<&str>, PLAYER_PATH, PLAYER_INTERFACE, "Seeked", &(position_micros,))
                .expect("emit Seeked");
        }
    }

    /// Claim one fake player's MPRIS name on the private bus WITHOUT
    /// exporting its interface — the "name before object export" window real
    /// players go through during startup.
    fn claim_fake(bus: &TestBus, identity: &str, status: PlaybackStatus) -> FakeGuard {
        let name = player_bus_name(identity).expect("valid fake identity");
        let state = Arc::new(Mutex::new(FakePlayerState::new(status)));
        let connection = ConnectionBuilder::address(bus.address.as_str())
            .expect("builder from private address")
            .name(name.as_str())
            .expect("claim fake player name")
            .build()
            .expect("connect fake player");
        FakeGuard {
            connection: Some(connection),
            state,
            hold: Arc::new(AtomicBool::new(false)),
            name,
            served: false,
        }
    }

    /// Serve one fake player on the private bus under its MPRIS name: claim
    /// the name and export the interface, ready for discovery.
    fn serve_fake(bus: &TestBus, identity: &str, status: PlaybackStatus) -> FakeGuard {
        let mut guard = claim_fake(bus, identity, status);
        guard.attach_interface();
        guard.served = true;
        guard
    }

    /// Run the real backend against the private bus and return its event
    /// receiver, command handle, and shared control (for exit assertions and
    /// captured-owner regressions). Both the watch thread and the command
    /// worker push onto the SAME calloop channel (one stream, like the audio
    /// backend's session wiring in `main`).
    fn backend_on(bus: &TestBus) -> (Channel<MediaEvent>, MediaHandle, Arc<WatchControl>) {
        let (tx, rx) = channel::<MediaEvent>();
        let (handle, control) = spawn_at(tx, Some(bus.address.clone()));
        (rx, handle, control)
    }

    fn event_identities(events: &[MediaEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                MediaEvent::Updated(p) => Some(p.identity.clone()),
                MediaEvent::Seeked { identity, .. } => Some(identity.clone()),
                _ => None,
            })
            .collect()
    }

    /// Bounded wait for the watch thread to be observed exiting; shutdown/drop
    /// must always terminate it, even when it is idle or reconnecting.
    fn wait_exited(control: &WatchControl, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !control.is_exited() {
            if Instant::now() >= deadline {
                panic!("{what} did not terminate the watch thread in time");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Bounded, test-only wait for one event matching `predicate` (the
    /// backend never polls; this helper only exists inside tests).
    fn expect_event(
        rx: &Channel<MediaEvent>,
        what: &str,
        predicate: impl Fn(&MediaEvent) -> bool,
    ) -> MediaEvent {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        let mut seen = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    if predicate(&event) {
                        return event;
                    }
                    seen.push(event);
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        panic!("no {what} event; saw {seen:#?}");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    /// Collect events until the terminator arrives, returning every event in
    /// between (inclusive). Used to assert a signal sequence EXACTLY, so a
    /// stray or duplicated update cannot hide inside a filter.
    fn collect_until(
        rx: &Channel<MediaEvent>,
        what: &str,
        terminator: impl Fn(&MediaEvent) -> bool,
    ) -> Vec<MediaEvent> {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        let mut seen = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    let done = terminator(&event);
                    seen.push(event);
                    if done {
                        return seen;
                    }
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        panic!("no {what} event; saw {seen:#?}");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    /// Bounded, test-only wait for a predicate on local state (fake player
    /// call recordings), failing with a message after [`EVENT_TIMEOUT`].
    fn expect_condition(what: &str, predicate: impl Fn() -> bool) {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        while !predicate() {
            if Instant::now() >= deadline {
                panic!("{what} never happened");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // ------------------------------------------------------------------
    // Private-bus integration tests.
    // ------------------------------------------------------------------

    #[test]
    fn backend_discovers_a_running_player_and_executes_commands() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "amberol", PlaybackStatus::Paused);
        let (rx, handle, _control) = backend_on(&bus);
        // Snapshot: the fake was running before the backend connected.
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else {
            unreachable!()
        };
        assert_eq!(players.len(), 1, "snapshot should hold exactly the fake");
        let player = &players[0];
        assert_eq!(player.identity, "amberol");
        assert_eq!(player.bus_name, "org.mpris.MediaPlayer2.amberol");
        assert_eq!(player.status, PlaybackStatus::Paused);
        assert!(player.paused());
        assert_eq!(player.track.title, "Fake Song");
        assert_eq!(player.track.artists, vec!["Fake Artist"]);
        assert_eq!(player.track.art_url, "https://example.com/cover.jpg");
        assert_eq!(player.track.length_micros, Some(240_000_000));
        assert!(player.can_play && player.can_pause);
        assert!(!player.owner.is_empty());
        // The displayed state carries the owner a click will bind to.
        let owner = player.owner.clone();

        // Reactive command path: Play flips the fake and its PropertiesChanged
        // comes back as an Updated event with the new state.
        assert!(handle.send(MediaCommand::Play {
            identity: "amberol".to_string(),
            owner: owner.clone(),
        }));
        let updated = expect_event(&rx, "Updated after Play", |event| {
            matches!(event, MediaEvent::Updated(player) if player.identity == "amberol")
        });
        let MediaEvent::Updated(player) = updated else {
            unreachable!()
        };
        assert_eq!(player.status, PlaybackStatus::Playing);
        assert!(player.is_playing());
        assert!(fake.calls().contains(&MediaCommandKind::Play));

        // Pause: the paused state reaches the UI as `Paused` again.
        assert!(handle.send(MediaCommand::Pause {
            identity: "amberol".to_string(),
            owner: owner.clone(),
        }));
        expect_event(&rx, "Updated after Pause", |event| {
            matches!(event, MediaEvent::Updated(player) if player.paused())
        });

        // Seeked signals surface as typed events.
        fake.emit_seeked(42_000_000);
        let seeked = expect_event(&rx, "Seeked", |event| {
            matches!(event, MediaEvent::Seeked { identity, .. } if identity == "amberol")
        });
        assert_eq!(
            seeked,
            MediaEvent::Seeked {
                identity: "amberol".to_string(),
                position_micros: 42_000_000
            }
        );

        // A command to a player that does not exist fails with a bounded
        // event — and the backend stays alive for later commands.
        assert!(handle.send(MediaCommand::Next {
            identity: "ghost".to_string(),
            owner: owner.clone(),
        }));
        let failed = expect_event(&rx, "CommandFailed for ghost", |event| {
            matches!(event, MediaEvent::CommandFailed { identity, .. } if identity == "ghost")
        });
        let MediaEvent::CommandFailed { command, reason, .. } = failed else {
            unreachable!()
        };
        assert_eq!(command, MediaCommandKind::Next);
        assert!(!reason.is_empty());
        assert!(reason.chars().count() <= REASON_LIMIT + 1);

        // The backend survived the failure: Stop lands on the real fake.
        assert!(handle.send(MediaCommand::Stop {
            identity: "amberol".to_string(),
            owner,
        }));
        expect_condition("Stop recorded on the fake", || {
            fake.calls().contains(&MediaCommandKind::Stop)
        });
        handle.shutdown();
    }

    #[test]
    fn backend_announces_late_players_and_removals() {
        let bus = spawn_private_bus();
        let (rx, handle, _control) = backend_on(&bus);

        // No players at connect: an empty snapshot.
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        assert!(matches!(started, MediaEvent::Started(players) if players.is_empty()));

        // A player appearing later is announced with its full state.
        let fake = serve_fake(&bus, "late", PlaybackStatus::Playing);
        let appeared = expect_event(&rx, "Appeared", |event| {
            matches!(event, MediaEvent::Appeared(player) if player.identity == "late")
        });
        let MediaEvent::Appeared(player) = appeared else {
            unreachable!()
        };
        assert_eq!(player.status, PlaybackStatus::Playing);
        assert_eq!(player.track.title, "Fake Song");
        assert_eq!(fake.identity(), "late");
        let owner = player.owner.clone();

        // The name is released: the backend announces the removal.
        drop(fake);
        expect_event(&rx, "Removed", |event| {
            matches!(event, MediaEvent::Removed(identity) if identity == "late")
        });

        // And commands to the vanished player fail without wedging anything.
        assert!(handle.send(MediaCommand::Play {
            identity: "late".to_string(),
            owner,
        }));
        expect_event(&rx, "CommandFailed for late", |event| {
            matches!(event, MediaEvent::CommandFailed { identity, .. } if identity == "late")
        });
        handle.shutdown();
    }

    #[test]
    fn appearing_player_does_not_double_emit() {
        let bus = spawn_private_bus();
        let (rx, handle, _control) = backend_on(&bus);
        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        // The player appears AFTER connect, so it arrives via Appeared.
        let fake = serve_fake(&bus, "late", PlaybackStatus::Playing);
        let appeared = expect_event(&rx, "Appeared", |event| {
            matches!(event, MediaEvent::Appeared(player) if player.identity == "late")
        });
        let MediaEvent::Appeared(player) = appeared else {
            unreachable!()
        };
        assert_eq!(player.status, PlaybackStatus::Playing);
        let owner = player.owner.clone();

        // The Appeared state seeds the diff baseline: a PropertiesChanged
        // carrying IDENTICAL state must not produce a duplicate Updated.
        fake.emit_changed("Fake Song");
        assert!(handle.send(MediaCommand::PlayPause {
            identity: "late".to_string(),
            owner,
        }));
        let sequence = collect_until(&rx, "sentinel Updated", |event| {
            matches!(event, MediaEvent::Updated(p) if p.identity == "late" && p.status == PlaybackStatus::Paused)
        });
        assert_eq!(
            sequence.len(),
            1,
            "identical-state signal must not double-emit after Appeared: {sequence:#?}"
        );
        handle.shutdown();
    }

    #[test]
    fn commands_never_reach_a_replacement_player() {
        let bus = spawn_private_bus();
        let original = serve_fake(&bus, "amberol", PlaybackStatus::Paused);
        let (rx, handle, _control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else {
            unreachable!()
        };
        assert!(players.iter().any(|p| p.identity == "amberol"));
        let owner_a = players
            .iter()
            .find(|p| p.identity == "amberol")
            .map(|p| p.owner.clone())
            .expect("amberol in snapshot");

        // Arm the fake's hold gate, then click Play on the DISPLAYED state
        // (owner A). The worker dispatches to A and parks on the gated reply:
        // the queue is now exactly the "command queued, worker busy" window.
        original.arm_hold();
        assert!(handle.send(MediaCommand::Play {
            identity: "amberol".to_string(),
            owner: owner_a.clone(),
        }));
        expect_condition("worker held inside the original player", || {
            original.calls().contains(&MediaCommandKind::Play)
        });
        let original_calls = original.calls();
        let original_hold = Arc::clone(&original.hold);

        // While the worker is held, the player is replaced and the watcher
        // CONFIRMS the replacement (Removed then Appeared with the new owner).
        original.hard_drop();
        expect_event(&rx, "Removed", |event| {
            matches!(event, MediaEvent::Removed(identity) if identity == "amberol")
        });
        let replacement = serve_fake(&bus, "amberol", PlaybackStatus::Playing);
        let appeared = expect_event(&rx, "Appeared", |event| {
            matches!(event, MediaEvent::Appeared(player) if player.identity == "amberol")
        });
        let MediaEvent::Appeared(player) = appeared else {
            unreachable!()
        };
        assert_eq!(player.owner, replacement.owner());

        // A click captured on the OLD displayed state is enqueued while the
        // worker is still held; it dequeues only after the replacement is
        // confirmed. Its carried owner is immutable — it must be REJECTED,
        // never routed to whoever owns the well-known name now.
        assert!(handle.send(MediaCommand::Play {
            identity: "amberol".to_string(),
            owner: owner_a.clone(),
        }));
        original_hold.store(false, Ordering::SeqCst);

        // Two failures are expected, in order: the held click times out on
        // the dead owner, then the stale click is rejected as replaced.
        let sequence = collect_until(&rx, "replaced CommandFailed", |event| {
            matches!(event, MediaEvent::CommandFailed { identity, reason, .. }
                if identity == "amberol" && reason.contains("replaced"))
        });
        for event in &sequence {
            let MediaEvent::CommandFailed { identity, .. } = event else {
                panic!("expected only CommandFailed events, got {event:?}");
            };
            assert_eq!(identity, "amberol");
        }
        assert!(
            replacement.calls().is_empty(),
            "the replacement must never receive an old player's click"
        );
        assert_eq!(
            original_calls,
            vec![MediaCommandKind::Play],
            "only the first (held) click reached the original player"
        );
        handle.shutdown();
    }

    #[test]
    fn replacement_player_takes_over_the_identity() {
        let bus = spawn_private_bus();
        let original = serve_fake(&bus, "swapper", PlaybackStatus::Paused);
        let (rx, handle, _control) = backend_on(&bus);
        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        original.release_name();
        expect_event(&rx, "Removed", |event| {
            matches!(event, MediaEvent::Removed(identity) if identity == "swapper")
        });
        let replacement = serve_fake(&bus, "swapper", PlaybackStatus::Playing);
        let appeared = expect_event(&rx, "Appeared", |event| {
            matches!(event, MediaEvent::Appeared(player) if player.identity == "swapper")
        });
        let MediaEvent::Appeared(player) = appeared else {
            unreachable!()
        };
        assert_eq!(player.owner, replacement.owner());
        assert_eq!(player.status, PlaybackStatus::Playing);

        // A signal from the PREVIOUS owner must not touch the new state.
        original.emit_changed("Stale Title");

        // Sentinel: exactly one event — the real transition on the new owner.
        assert!(handle.send(MediaCommand::Pause {
            identity: "swapper".to_string(),
            owner: replacement.owner(),
        }));
        let sequence = collect_until(&rx, "sentinel Updated", |event| {
            matches!(event, MediaEvent::Updated(p) if p.identity == "swapper" && p.status == PlaybackStatus::Paused)
        });
        let MediaEvent::Updated(sentinel) = &sequence[0] else {
            panic!("expected the sentinel update: {sequence:#?}");
        };
        assert_eq!(sentinel.owner, replacement.owner());
        assert_eq!(
            sequence.len(),
            1,
            "stale-owner signal must produce no event: {sequence:#?}"
        );
        expect_condition("Pause recorded on the replacement", || {
            replacement.calls().contains(&MediaCommandKind::Pause)
        });
        assert!(original.calls().is_empty());
        handle.shutdown();
    }

    #[test]
    fn shutdown_before_subscription_terminates() {
        let bus = spawn_private_bus();
        let _fake = serve_fake(&bus, "early", PlaybackStatus::Paused);
        let (tx, rx) = channel::<MediaEvent>();
        let control = WatchControl::new(Some(bus.address.clone()));
        let watch_control = Arc::clone(&control);
        let release_gate = Arc::clone(&control);
        let address = bus.address.clone();

        // Park the watcher AFTER its cancellation checkpoint but BEFORE it
        // subscribes, then cancel: the wake pill is broadcast to a bus with
        // no subscriber and is lost. Releasing the gate lets the watcher
        // subscribe with the flag already set — it must exit at its post-
        // subscription checkpoint instead of parking in signals.next().
        watch_control.hold_startup.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            let _ = watch_at(tx, Some(&address), &watch_control);
        });
        std::thread::sleep(Duration::from_millis(100)); // watcher parked at the gate
        cancel_and_wake_detached(&control);
        release_gate.hold_startup.store(false, Ordering::SeqCst);
        wait_exited(&control, "shutdown before subscription");
        // A cancelled watcher must not have announced anything.
        assert!(
            rx.try_recv().is_err(),
            "cancelled watcher must not deliver events"
        );
    }

    #[test]
    fn queued_disappearance_spares_the_replacement_player() {
        let bus = spawn_private_bus();
        let decoy = serve_fake(&bus, "aaa", PlaybackStatus::Stopped); // parks the snapshot GetAll
        decoy.arm_hold();
        let original = serve_fake(&bus, "amberol", PlaybackStatus::Paused);
        let (rx, handle, _control) = backend_on(&bus);
        expect_condition("watcher parked resolving the decoy", || fake_lock(&decoy.state).getter_parks >= 1);

        // Swap A→B while parked; both lifecycle signals queue behind it.
        original.release_name();
        let replacement = serve_fake(&bus, "amberol", PlaybackStatus::Playing);
        decoy.release_hold();

        expect_event(&rx, "Started", |event| {
            matches!(event, MediaEvent::Started(players)
                if players.iter().any(|p| p.identity == "amberol" && p.owner == replacement.owner()))
        });

        assert!(handle.send(MediaCommand::PlayPause {
            identity: "amberol".to_string(),
            owner: replacement.owner(),
        }));
        let sequence = collect_until(&rx, "sentinel Updated", |event| {
            matches!(event, MediaEvent::Updated(p)
                if p.identity == "amberol" && p.status == PlaybackStatus::Paused)
        });
        assert!(matches!(&sequence[0], MediaEvent::Updated(p) if p.owner == replacement.owner()));
        assert_eq!(sequence.len(), 1, "stale disappearance removed the replacement: {sequence:#?}");
        handle.shutdown();
    }

    #[test]
    fn one_connection_owning_two_names_updates_both() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "multi-one", PlaybackStatus::Paused);
        fake.claim_extra_name("multi-two");
        let (rx, handle, _control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else {
            unreachable!()
        };
        assert_eq!(players.iter().map(|p| p.identity.as_str()).collect::<Vec<_>>(), vec!["multi-one", "multi-two"]);
        assert!(players.iter().all(|p| p.owner == fake.owner()));
        let owner = fake.owner();

        assert!(handle.send(MediaCommand::PlayPause { identity: "multi-one".to_string(), owner }));
        let sequence = collect_until(&rx, "second identity update", |event| {
            matches!(event, MediaEvent::Updated(p)
                if p.identity == "multi-two" && p.status == PlaybackStatus::Playing)
        });
        assert_eq!(event_identities(&sequence), vec!["multi-one", "multi-two"], "both must update: {sequence:#?}");

        // Seeked reaches both identities too, deterministically ordered.
        fake.emit_seeked(77_000_000);
        let seeks = collect_until(&rx, "second identity seek", |event| {
            matches!(event, MediaEvent::Seeked { identity, .. } if identity == "multi-two")
        });
        assert_eq!(event_identities(&seeks), vec!["multi-one", "multi-two"], "seek must hit both: {seeks:#?}");
        handle.shutdown();
    }

    #[test]
    fn shutdown_discards_queued_commands() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "held", PlaybackStatus::Paused);
        let (rx, handle, control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else {
            unreachable!()
        };
        let owner = players[0].owner.clone();

        // Hold the worker on the first click's reply, then queue a second
        // click behind it. Shutdown must terminate the worker and DISCARD the
        // queued command — playback must not change after termination.
        fake.arm_hold();
        assert!(handle.send(MediaCommand::Play {
            identity: "held".to_string(),
            owner: owner.clone(),
        }));
        expect_condition("worker held inside the fake", || {
            fake.calls().contains(&MediaCommandKind::Play)
        });
        assert!(handle.send(MediaCommand::Stop {
            identity: "held".to_string(),
            owner,
        }));
        handle.shutdown();

        // Complete the held reply: the queued Stop must never dispatch.
        fake.release_hold();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            fake.calls(),
            vec![MediaCommandKind::Play],
            "a queued command must be discarded after shutdown"
        );
        wait_exited(&control, "shutdown with a queued command");
    }

    #[test]
    fn receiver_loss_cancels_the_worker() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "real", PlaybackStatus::Paused);
        let (rx, handle, control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else {
            unreachable!()
        };
        let owner = players[0].owner.clone();

        // The event receiver is gone while the handle stays alive. A click
        // on a vanished player fails and its CommandFailed send fails too —
        // that must propagate cancellation so the NEXT (valid) click is
        // discarded instead of changing playback nobody observes.
        drop(rx);
        assert!(handle.send(MediaCommand::Next {
            identity: "ghost".to_string(),
            owner: owner.clone(),
        }));
        assert!(handle.send(MediaCommand::Play {
            identity: "real".to_string(),
            owner,
        }));
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            fake.calls().is_empty(),
            "worker must stop executing commands after receiver loss: {:?}",
            fake.calls()
        );
        handle.shutdown();
        wait_exited(&control, "shutdown after receiver loss");
    }

    #[test]
    fn shutdown_does_not_block_the_caller_with_a_dead_bus() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "gone", PlaybackStatus::Paused);
        let (rx, handle, control) = backend_on(&bus);
        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        // Bus gone: the wake pill cannot be delivered, yet shutdown() must
        // return promptly (the pill work happens on a detached helper).
        drop(fake);
        drop(bus);
        let began = Instant::now();
        handle.shutdown();
        assert!(
            began.elapsed() < Duration::from_millis(500),
            "shutdown blocked the caller for {:?}",
            began.elapsed()
        );
        wait_exited(&control, "shutdown with a dead bus");
    }

    #[test]
    fn shutdown_terminates_an_idle_watcher() {
        let bus = spawn_private_bus();
        let _fake = serve_fake(&bus, "idle", PlaybackStatus::Paused);
        let (rx, handle, control) = backend_on(&bus);
        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        handle.shutdown();
        wait_exited(&control, "shutdown of an idle watcher");
    }

    #[test]
    fn drop_terminates_an_idle_watcher() {
        let bus = spawn_private_bus();
        let _fake = serve_fake(&bus, "idle", PlaybackStatus::Paused);
        let (rx, handle, control) = backend_on(&bus);
        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        drop(handle);
        wait_exited(&control, "drop of an idle watcher");
    }

    #[test]
    fn reconnect_backoff_respects_cancellation() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "flaky", PlaybackStatus::Paused);
        let (rx, handle, control) = backend_on(&bus);
        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        // Kill the bus: the watch loop errors out and enters the reconnect
        // backoff, which retries forever against a dead daemon.
        drop(fake);
        drop(bus);
        std::thread::sleep(Duration::from_millis(100));

        // Cancellation must interrupt the backoff, not wait it out.
        handle.shutdown();
        wait_exited(&control, "shutdown during reconnect backoff");
    }

    #[test]
    fn disconnect_invalidates_previous_playback_on_the_private_bus() {
        // BLOCK (review): a reconnect must not silently keep the last
        // snapshot — after the daemon dies, the UI's retained players are
        // stale and the island would keep "playing" a song nobody can
        // play. The next event after the crash must be a bounded `Lost`.
        let mut bus = spawn_private_bus();
        let _fake = serve_fake(&bus, "amberol", PlaybackStatus::Playing);
        let (rx, handle, control) = backend_on(&bus);
        expect_event(&rx, "Started with a playing player", |event| {
            matches!(event,
                MediaEvent::Started(players) if players.iter().any(|p| p.is_playing()))
        });

        // The daemon dies under the running backend.
        bus.crash();
        let lost = expect_event(&rx, "Lost after the bus died", |event| {
            matches!(event,
                MediaEvent::Lost(reason) if !reason.is_empty()
                    && reason.chars().count() <= REASON_LIMIT + 1)
        });
        assert!(matches!(lost, MediaEvent::Lost(_)));

        // Shutdown still terminates the watcher (it is reconnect-looping
        // against a dead bus); nothing may hang on the dead socket.
        handle.shutdown();
        wait_exited(&control, "shutdown after the bus died");
    }

    #[test]
    fn player_visible_after_delayed_interface_export() {
        let bus = spawn_private_bus();
        // Name claimed BEFORE the interface exists — the startup window where
        // the snapshot GetAll fails and the player would be lost forever.
        let fake = claim_fake(&bus, "late-export", PlaybackStatus::Paused);
        let (rx, handle, _control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        assert!(
            matches!(started, MediaEvent::Started(players) if players.iter().all(|p| p.identity != "late-export")),
            "unexported player must not be in the snapshot"
        );

        // The player finishes exporting and emits — recovery must find it
        // from its own signal, without any polling.
        fake.attach_interface();
        fake.emit_changed("Fake Song");
        let appeared = expect_event(&rx, "Appeared after late export", |event| {
            matches!(event, MediaEvent::Appeared(player) if player.identity == "late-export")
        });
        let MediaEvent::Appeared(player) = appeared else {
            unreachable!()
        };
        assert_eq!(player.owner, fake.owner());
        assert_eq!(player.track.title, "Fake Song");
        assert_eq!(player.track.art_url, "https://example.com/cover.jpg");
        assert_eq!(player.status, PlaybackStatus::Paused);
        let owner = player.owner.clone();

        // The recovered state seeds the dedup baseline like any other.
        fake.emit_changed("Fake Song");
        assert!(handle.send(MediaCommand::PlayPause {
            identity: "late-export".to_string(),
            owner,
        }));
        let sequence = collect_until(&rx, "sentinel Updated", |event| {
            matches!(event, MediaEvent::Updated(p) if p.identity == "late-export" && p.status == PlaybackStatus::Playing)
        });
        assert_eq!(sequence.len(), 1, "no duplicate update after recovery: {sequence:#?}");
        handle.shutdown();
    }

    #[test]
    fn lifecycle_signals_from_non_bus_senders_are_ignored() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "solo", PlaybackStatus::Paused);
        let (rx, handle, _control) = backend_on(&bus);
        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        // A connection that is NOT the bus broadcasts a spoofed
        // NameOwnerChanged announcing our player's removal. Lifecycle comes
        // only from org.freedesktop.DBus; this must be ignored.
        let stranger = ConnectionBuilder::address(bus.address.as_str())
            .expect("builder")
            .build()
            .expect("connect stranger");
        stranger
            .emit_signal(
                None::<&str>,
                PLAYER_PATH,
                "org.freedesktop.DBus",
                "NameOwnerChanged",
                &(
                    "org.mpris.MediaPlayer2.solo".to_string(),
                    fake.owner(),
                    String::new(),
                ),
            )
            .expect("emit spoofed lifecycle");

        // Sentinel: the real transition must be the ONLY event — no Removed,
        // and the command must still dispatch to the tracked player.
        assert!(handle.send(MediaCommand::PlayPause {
            identity: "solo".to_string(),
            owner: fake.owner(),
        }));
        let sequence = collect_until(&rx, "sentinel Updated", |event| {
            matches!(event, MediaEvent::Updated(p) if p.identity == "solo" && p.status == PlaybackStatus::Playing)
        });
        assert!(
            sequence.iter().all(|event| !matches!(event, MediaEvent::Removed(_))),
            "spoofed lifecycle must not remove the player: {sequence:#?}"
        );
        assert_eq!(sequence.len(), 1, "only the sentinel update expected: {sequence:#?}");
        expect_condition("PlayPause recorded on the fake", || {
            fake.calls().contains(&MediaCommandKind::PlayPause)
        });
        handle.shutdown();
    }

    #[test]
    fn hyphenated_identity_round_trips_on_the_bus() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "good-vibes_2", PlaybackStatus::Playing);
        let (rx, handle, _control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else {
            unreachable!()
        };
        assert!(players.iter().any(|p| p.identity == "good-vibes_2"));
        let owner = players
            .iter()
            .find(|p| p.identity == "good-vibes_2")
            .map(|p| p.owner.clone())
            .expect("hyphenated player in snapshot");
        assert!(handle.send(MediaCommand::Play {
            identity: "good-vibes_2".to_string(),
            owner,
        }));
        expect_condition("Play recorded on the hyphenated fake", || {
            fake.calls().contains(&MediaCommandKind::Play)
        });
        handle.shutdown();
    }

    #[test]
    fn backend_tracks_two_players_independently_and_routes_commands() {
        let bus = spawn_private_bus();
        let alpha = serve_fake(&bus, "alpha", PlaybackStatus::Paused);
        let beta = serve_fake(&bus, "beta", PlaybackStatus::Playing);
        let (rx, handle, _control) = backend_on(&bus);

        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else {
            unreachable!()
        };
        let identities: Vec<&str> = players.iter().map(|p| p.identity.as_str()).collect();
        assert_eq!(identities, vec!["alpha", "beta"], "snapshot must be sorted");
        assert_eq!(players[0].status, PlaybackStatus::Paused);
        assert_eq!(players[1].status, PlaybackStatus::Playing);
        let owner_alpha = players[0].owner.clone();
        let owner_beta = players[1].owner.clone();

        // A command is routed to exactly the targeted player.
        assert!(handle.send(MediaCommand::Play {
            identity: "alpha".to_string(),
            owner: owner_alpha,
        }));
        let updated = expect_event(&rx, "Updated for alpha", |event| {
            matches!(event, MediaEvent::Updated(player) if player.identity == "alpha")
        });
        let MediaEvent::Updated(player) = updated else {
            unreachable!()
        };
        assert_eq!(player.status, PlaybackStatus::Playing);
        assert!(alpha.calls().contains(&MediaCommandKind::Play));
        assert!(beta.calls().is_empty(), "beta must stay untouched");

        // And the other player independently.
        assert!(handle.send(MediaCommand::Next {
            identity: "beta".to_string(),
            owner: owner_beta,
        }));
        expect_condition("Next recorded on beta", || {
            beta.calls().contains(&MediaCommandKind::Next)
        });
        assert!(!alpha.calls().contains(&MediaCommandKind::Next));
        handle.shutdown();
    }

    #[test]
    fn properties_from_unknown_owners_are_dropped() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "solo", PlaybackStatus::Paused);
        let (rx, handle, _control) = backend_on(&bus);

        expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));

        // A connection that owns NO MPRIS name broadcasts a PropertiesChanged
        // (the stale-owner shape: after a name transfer, the old owner's
        // in-flight signals look exactly like this). The backend must drop it.
        let stranger = ConnectionBuilder::address(bus.address.as_str())
            .expect("builder")
            .build()
            .expect("connect stranger");
        stranger
            .emit_signal(
                None::<&str>,
                PLAYER_PATH,
                PROPERTIES_INTERFACE,
                "PropertiesChanged",
                &(
                    PLAYER_INTERFACE,
                    string_map(&[("xesam:title", "STALE")]),
                    Vec::<String>::new(),
                ),
            )
            .expect("emit stale PropertiesChanged");

        // Sentinel: a real command after the stale signal. `Started` was
        // already consumed above, so exactly ONE event (the sentinel update)
        // must arrive: the stale signal reached the watch loop BEFORE the
        // sentinel's own PropertiesChanged, and if it were mis-attributed it
        // would appear as an extra Updated here.
        assert!(handle.send(MediaCommand::PlayPause {
            identity: "solo".to_string(),
            owner: fake.owner(),
        }));
        let sequence = collect_until(
            &rx,
            "sentinel Updated",
            |event| {
                matches!(event, MediaEvent::Updated(player) if player.identity == "solo" && player.status == PlaybackStatus::Playing)
            },
        );
        let MediaEvent::Updated(player) = &sequence[0] else {
            panic!("expected exactly one Updated: {sequence:#?}");
        };
        let expected = PlayerState {
            identity: "solo".to_string(),
            bus_name: "org.mpris.MediaPlayer2.solo".to_string(),
            owner: player.owner.clone(),
            status: PlaybackStatus::Playing,
            track: fake_track("Fake Song"),
            position_micros: Some(0),
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            can_seek: true,
        };
        assert_eq!(
            sequence,
            vec![MediaEvent::Updated(expected)],
            "exactly the sentinel update expected — the stale signal must produce no event"
        );
        expect_condition("PlayPause recorded on the fake", || {
            fake.calls().contains(&MediaCommandKind::PlayPause)
        });
        handle.shutdown();
    }

    /// The metadata subset served by every fake player (mirrors the fake's
    /// `metadata` property).
    fn fake_track(title: &str) -> TrackMeta {
        TrackMeta {
            title: title.to_string(),
            artists: vec!["Fake Artist".to_string()],
            album: String::new(),
            art_url: "https://example.com/cover.jpg".to_string(),
            length_micros: Some(240_000_000),
            track_id: Some("/org/mpris/MediaPlayer2/Track/1".to_string()),
        }
    }

    #[test]
    fn backend_seeks_the_captured_owner_and_reports_the_new_position() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "amberol", PlaybackStatus::Playing);
        let (rx, handle, _control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else { unreachable!() };
        let player = &players[0];
        let owner = player.owner.clone();
        let track_id = player.track.track_id.clone().expect("the fake names its track");

        assert!(handle.send(MediaCommand::SetPosition {
            identity: "amberol".into(),
            owner: owner.clone(),
            track_id: track_id.clone(),
            position_micros: 42_000_000,
        }));
        expect_condition("SetPosition applied to the fake", || {
            let state = fake_lock(&fake.state);
            state.position == 42_000_000
                && state.last_track_id.as_deref() == Some(track_id.as_str())
                && state.calls.contains(&MediaCommandKind::SetPosition)
        });
        // The player's mandated Seeked signal carries the new position to
        // the UI (a seek is not re-read: that could race the update).
        fake.emit_seeked(42_000_000);
        let seeked = expect_event(&rx, "Seeked after SetPosition", |event| {
            matches!(event, MediaEvent::Seeked { position_micros: 42_000_000, .. })
        });
        assert!(matches!(seeked, MediaEvent::Seeked { position_micros: 42_000_000, .. }));
        handle.shutdown();
    }

    #[test]
    fn a_command_re_reads_a_capability_the_player_never_signalled() {
        let bus = spawn_private_bus();
        let fake = serve_fake(&bus, "amberol", PlaybackStatus::Playing);
        fake_lock(&fake.state).can_go_next = false;
        let (rx, handle, _control) = backend_on(&bus);
        let started = expect_event(&rx, "Started", |event| matches!(event, MediaEvent::Started(_)));
        let MediaEvent::Started(players) = started else { unreachable!() };
        assert!(!players[0].can_go_next, "the UI saw the momentary false");
        let owner = players[0].owner.clone();

        // The player flips CanGoNext back to true but emits nothing, and
        // the Next command is silent too: only the post-command re-read
        // can bring the current state back to the controls.
        fake_lock(&fake.state).can_go_next = true;
        fake_lock(&fake.state).silent = true;
        assert!(handle.send(MediaCommand::Next { identity: "amberol".into(), owner }));
        let updated = expect_event(&rx, "converged Updated", |event| {
            matches!(event, MediaEvent::Updated(player) if player.can_go_next)
        });
        let MediaEvent::Updated(player) = updated else { unreachable!() };
        assert!(player.can_go_next, "controls re-derive from the current state");
        handle.shutdown();
    }


}
