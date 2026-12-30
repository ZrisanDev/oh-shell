//! Minimal `org.freedesktop.Notifications` daemon (F2 T5, spec S4; F17 T14
//! adds the bounded toast stack, urgency expiry, image hints and takeover).
//!
//! [`spawn`] starts a blocking D-Bus worker in its own thread, mirroring the
//! tray client: notification events are pushed as typed
//! [`NotificationEvent`]s into the calloop channel, never polled. The daemon
//! name is claimed with `DoNotQueue` only when it is free; when dunst, mako or
//! any other daemon already owns it, the worker subscribes to the bus driver's
//! `NameOwnerChanged` signal for the name — event-driven, no idle timers —
//! and claims it the moment that daemon exits, without a shell restart.
//!
//! The visible set is a bounded stack ([`MAX_VISIBLE`], oldest evicted): the
//! worker owns expiry (the serve loop sleeps until the nearest deadline,
//! emits `NotificationClosed` and pushes [`NotificationEvent::Hide`]).
//! Critical urgency never expires on its own; low urgency defaults shorter
//! than normal. A click sends [`Command::Dismiss`], which emits the same
//! signal with reason 2.
//!
//! Image hints (`image-data` / `image_data` / `icon_data`) decode into a
//! bounded [`NotifImage`] (at most [`IMAGE_MAX`] px per side, straight RGBA),
//! so one notification can carry its own icon without any theme lookup.
//!
//! Deferred (documented, not advertised in `GetCapabilities`): action buttons
//! and `ActionInvoked`, and persistence across daemon restarts.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender as CommandSender};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use calloop::channel::Sender;
use zbus::blocking::{Connection, MessageIterator};
use zbus::fdo::{NameOwnerChanged, RequestNameFlags, RequestNameReply};
use zbus::{MatchRule, zvariant::{OwnedValue, Value}};

/// Well-known name of the notification daemon.
pub const SERVICE: &str = "org.freedesktop.Notifications";
/// Object path of the notification daemon.
pub const PATH: &str = "/org/freedesktop/Notifications";
/// Interface implemented by the daemon.
pub const INTERFACE: &str = "org.freedesktop.Notifications";

/// `NotificationClosed` reason: the timeout elapsed.
pub const REASON_EXPIRED: u32 = 1;
/// `NotificationClosed` reason: the user dismissed the banner.
pub const REASON_DISMISSED: u32 = 2;
/// `NotificationClosed` reason: `CloseNotification` was called.
pub const REASON_CLOSED: u32 = 3;

/// Timeout used when the client passes 0 or -1 (server decides).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Low urgency's shorter default: routine notices leave the stack sooner
/// than normal ones (F17 T14, expiry by urgency).
pub const LOW_TIMEOUT: Duration = Duration::from_millis(3500);

/// The visible stack's bound: the newest notification wins, the oldest
/// visible one is evicted (and closed with the expiry reason) past it.
pub const MAX_VISIBLE: usize = 4;

/// The decoded image hint's bound: at most this many pixels per side,
/// so one notification can never hold more than 48×48×4 bytes of image.
pub const IMAGE_MAX: u32 = 48;

/// Urgency's effect on expiry (F17 T14): critical never expires on its
/// own (the caller or the user closes it — the mako/dunst convention),
/// low defaults shorter than normal; a positive client timeout wins
/// for low and normal either way.
pub fn timeout_for_urgency(expire_timeout: i32, urgency: Urgency) -> Option<Duration> {
    match urgency {
        Urgency::Critical => None,
        Urgency::Low => Some(if expire_timeout > 0 {
            Duration::from_millis(expire_timeout as u64)
        } else {
            LOW_TIMEOUT
        }),
        Urgency::Normal => Some(timeout_for(expire_timeout)),
    }
}

/// v1 urgency hint; only affects the banner border for now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

impl Urgency {
    fn from_level(level: u8) -> Self {
        match level {
            0 => Self::Low,
            2 => Self::Critical,
            _ => Self::Normal,
        }
    }
}

/// One notification shown by the stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    /// The decoded image hint, when the sender provided one (bounded:
    /// [`IMAGE_MAX`] px per side). Shared, never copied per draw.
    pub image: Option<Arc<NotifImage>>,
    /// How long the banner stays visible; `None` never expires (the
    /// critical's own rule).
    pub timeout: Option<Duration>,
}

impl Notification {
    /// Icon name to resolve: the explicit app icon, else the application name.
    pub fn icon_name(&self) -> &str {
        if self.app_icon.is_empty() {
            &self.app_name
        } else {
            &self.app_icon
        }
    }
}

/// Typed events pushed to the parent's calloop channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotificationEvent {
    /// Show (or replace) the banner.
    Show(Notification),
    /// The notification `id` is no longer visible.
    Hide(u32),
    /// A notification arrived — sent ALWAYS, even under do-not-disturb,
    /// so the center's history never misses one (F9 S1/S2).
    Received(Notification),
}

/// Commands from the UI back to the daemon worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// A notification state changed; recompute the sleep deadline.
    Wake,
    /// Close `id` with a `NotificationClosed` reason.
    Close { id: u32, reason: u32 },
    /// The user clicked the banner (reason 2).
    Dismiss(u32),
    /// Toggle do-not-disturb (F9 S2): banners gate, history doesn't.
    SetDnd(bool),
}

/// Which side of the daemon name this connection plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// We own `org.freedesktop.Notifications`: serve it.
    Daemon,
    /// Another daemon owns it: log and leave it alone.
    Skip,
}

/// Map a `RequestName` reply to a role.
///
/// Only an unowned name is claimed (`DoNotQueue`, never `ReplaceExisting`),
/// so dunst/mako or any existing daemon keeps ownership.
pub fn role_from_reply(reply: RequestNameReply) -> Role {
    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => Role::Daemon,
        RequestNameReply::Exists | RequestNameReply::InQueue => Role::Skip,
    }
}

/// Banner timeout for a `Notify` `expire_timeout` argument.
///
/// Positive values are milliseconds; 0 and -1 fall back to
/// [`DEFAULT_TIMEOUT`] as specified for v1.
pub fn timeout_for(expire_timeout: i32) -> Duration {
    if expire_timeout > 0 {
        Duration::from_millis(expire_timeout as u64)
    } else {
        DEFAULT_TIMEOUT
    }
}

/// Capabilities actually implemented in v1: body text only.
pub fn capabilities() -> Vec<String> {
    vec!["body".to_string()]
}

/// Read the `urgency` hint (0 low, 1 normal, 2 critical); unknown values are
/// normal.
pub fn urgency_from_hints(hints: &HashMap<String, OwnedValue>) -> Urgency {
    let Some(value) = hints.get("urgency") else {
        return Urgency::Normal;
    };
    if let Ok(value) = value.try_clone() {
        if let Ok(level) = u8::try_from(value) {
            return Urgency::from_level(level);
        }
    }
    if let Ok(value) = value.try_clone() {
        if let Ok(level) = i32::try_from(value) {
            return Urgency::from_level(level.clamp(0, 2) as u8);
        }
    }
    Urgency::Normal
}

/// A notification's decoded image hint: straight-alpha RGBA, bounded to
/// [`IMAGE_MAX`] px per side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifImage {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` straight-alpha RGBA bytes.
    pub rgba: Vec<u8>,
}

/// Reads the notification's image hint: `image-data` (the spec's spelling),
/// `image_data` (older glib senders) and `icon_data` (last fallback), in that
/// order. Anything absent or malformed yields `None` — never a guess.
pub fn image_from_hints(hints: &HashMap<String, OwnedValue>) -> Option<Arc<NotifImage>> {
    for key in ["image-data", "image_data", "icon_data"] {
        if let Some(value) = hints.get(key) {
            if let Some(image) = bounded_image_from_value(value) {
                return Some(Arc::new(image));
            }
        }
    }
    None
}

/// Decodes one `(iiibiiay)` image-hint value: width, height, rowstride,
/// has-alpha, sample bits, channels, then the raw ARGB32 bytes (spec byte
/// order: B, G, R, A per little-endian pixel). The decode never allocates
/// more than [`IMAGE_MAX`]² × 4 bytes: larger sources are nearest-sampled
/// down, so hostile dimensions cost time, not memory.
fn bounded_image_from_value(value: &OwnedValue) -> Option<NotifImage> {
    let Value::Structure(structure) = &**value else {
        return None;
    };
    let fields = structure.fields();
    if fields.len() != 7 {
        return None;
    }
    let number = |field: &Value| -> Option<i32> {
        match field {
            Value::I32(raw) => Some(*raw),
            Value::U8(raw) => Some(i32::from(*raw)),
            Value::U32(raw) => i32::try_from(*raw).ok(),
            _ => None,
        }
    };
    let width = number(&fields[0])?;
    let height = number(&fields[1])?;
    let rowstride = number(&fields[2])?;
    let has_alpha = match &fields[3] {
        Value::Bool(raw) => *raw,
        _ => return None,
    };
    let bits = number(&fields[4])?;
    let channels = number(&fields[5])?;
    let Value::Array(data) = &fields[6] else {
        return None;
    };
    // Only 8-bit ARGB32 with 3 or 4 channels is defined by the spec; a
    // preview (bits != 8) or a stranger layout is not decodable here.
    if bits != 8 || !(channels == 3 || channels == 4) {
        return None;
    }
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    if width == 0 || height == 0 {
        return None;
    }
    let channels = channels as usize;
    let rowstride = usize::try_from(rowstride).ok()?;
    let row = width as usize * channels;
    if rowstride < row || data.len() < rowstride * (height as usize - 1) + row {
        return None;
    }
    // The raw bytes, flattened once; any non-byte element rejects.
    let bytes: Option<Vec<u8>> = data
        .iter()
        .map(|value| match value {
            Value::U8(raw) => Some(*raw),
            _ => None,
        })
        .collect();
    let Some(bytes) = bytes else {
        return None;
    };
    let source = |x: u32, y: u32| -> [u8; 4] {
        let base = y as usize * rowstride + x as usize * channels;
        let byte = |index: usize| -> u8 { bytes.get(index).copied().unwrap_or(0) };
        let (b, g, r) = (byte(base), byte(base + 1), byte(base + 2));
        // A fully opaque source (channels 3) carries no alpha byte; the
        // `has_alpha` flag only matters when the 4th channel exists.
        let a = if has_alpha && channels == 4 { byte(base + 3) } else { 255 };
        [r, g, b, a]
    };
    // The bounded target: the longest side never exceeds IMAGE_MAX; a
    // fitting source copies 1:1.
    let shrink = (IMAGE_MAX as f32 / width.max(height) as f32).min(1.0);
    let out_w = ((width as f32 * shrink).round() as u32).clamp(1, IMAGE_MAX);
    let out_h = ((height as f32 * shrink).round() as u32).clamp(1, IMAGE_MAX);
    let mut rgba = Vec::with_capacity(out_w as usize * out_h as usize * 4);
    for y in 0..out_h {
        let sy = (y as u64 * u64::from(height) / u64::from(out_h)) as u32;
        for x in 0..out_w {
            let sx = (x as u64 * u64::from(width) / u64::from(out_w)) as u32;
            rgba.extend_from_slice(&source(sx, sy));
        }
    }
    Some(NotifImage { width: out_w, height: out_h, rgba })
}

#[derive(Clone, Debug)]
struct LiveNotification {
    notification: Notification,
    /// The expiry instant; `None` never expires (critical urgency).
    deadline: Option<Instant>,
}

/// What one `Notify` call did to the visible stack: the notification to
/// display (when shown), and the older entries the bounded stack evicted
/// (the caller emits their `NotificationClosed` and hides them).
#[derive(Debug)]
pub struct NotifyOutcome {
    pub notification: Notification,
    pub shown: bool,
    pub evicted: Vec<Notification>,
}

/// Bookkeeping behind the daemon interface, free of D-Bus types so the state
/// transitions can be unit tested without a bus.
#[derive(Debug)]
pub struct DaemonState {
    /// The visible stack, oldest first, bounded at [`MAX_VISIBLE`].
    visible: Vec<LiveNotification>,
    next_id: u32,
    /// Do-not-disturb: new banners are suppressed EXCEPT critical urgency
    /// (mako/dunst standard); history is unaffected (F9 S2).
    dnd: bool,
}

impl Default for DaemonState {
    fn default() -> Self {
        Self { visible: Vec::new(), next_id: 1, dnd: false }
    }
}

impl DaemonState {
    /// Apply a `Notify` call at `now`; returns what to display and what the
    /// bounded stack evicted. `replaces_id` updates an existing entry in
    /// place (its position moves to the newest slot).
    #[allow(clippy::too_many_arguments)]
    pub fn notify(
        &mut self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        hints: &HashMap<String, OwnedValue>,
        expire_timeout: i32,
        now: Instant,
    ) -> NotifyOutcome {
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            id
        };
        // Keep future generated ids from colliding with a reused client id.
        self.next_id = self.next_id.max(id.saturating_add(1).max(1));

        let urgency = urgency_from_hints(hints);
        let timeout = timeout_for_urgency(expire_timeout, urgency);
        let notification = Notification {
            id,
            app_name: app_name.to_string(),
            app_icon: app_icon.to_string(),
            summary: summary.to_string(),
            body: body.to_string(),
            urgency,
            image: image_from_hints(hints),
            timeout,
        };
        // F9 S2: under DND only critical urgency shows a banner — but the
        // caller still gets the notification (the Received event carries
        // it to the center's history either way).
        let shown = !self.dnd || notification.urgency == Urgency::Critical;
        let mut evicted = Vec::new();
        if shown {
            // A replaced id leaves its old entry (the caller's Show carries
            // the same id; no close is emitted — the spec's replaces rule).
            self.visible.retain(|live| live.notification.id != id);
            self.visible.push(LiveNotification {
                notification: notification.clone(),
                // A critical's `None` deadline never arms a timer.
                deadline: timeout.map(|timeout| now + timeout),
            });
            while self.visible.len() > MAX_VISIBLE {
                if let Some(oldest) = self.visible.first().map(|live| live.notification.clone()) {
                    evicted.push(oldest);
                }
                self.visible.remove(0);
            }
        }
        NotifyOutcome { notification, shown, evicted }
    }

    /// Toggle do-not-disturb (F9 S2).
    pub fn set_dnd(&mut self, on: bool) {
        self.dnd = on;
    }

    /// Whether do-not-disturb is on (tests only).
    #[cfg(test)]
    pub fn dnd(&self) -> bool {
        self.dnd
    }

    /// The nearest expiry deadline over the visible stack, if any — a
    /// critical-only stack never arms a timer (it dismisses by hand).
    pub fn next_deadline(&self) -> Option<Instant> {
        self.visible.iter().filter_map(|live| live.deadline).min()
    }

    /// The visible stack, oldest first (tests only).
    #[cfg(test)]
    pub fn visible(&self) -> Vec<Notification> {
        self.visible.iter().map(|live| live.notification.clone()).collect()
    }

    /// Removes every visible notification whose deadline has passed.
    pub fn expire(&mut self, now: Instant) -> Vec<Notification> {
        let mut expired = Vec::new();
        self.visible.retain(|live| {
            if live.deadline.is_some_and(|deadline| deadline <= now) {
                expired.push(live.notification.clone());
                false
            } else {
                true
            }
        });
        expired
    }

    /// Removes the visible notification matching `id`, wherever it sits in
    /// the stack.
    pub fn close(&mut self, id: u32) -> Option<Notification> {
        let index = self.visible.iter().position(|live| live.notification.id == id)?;
        Some(self.visible.remove(index).notification)
    }
}

fn lock_state(state: &Arc<Mutex<DaemonState>>) -> MutexGuard<'_, DaemonState> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Server side of `org.freedesktop.Notifications`.
struct NotificationServer {
    state: Arc<Mutex<DaemonState>>,
    events: Sender<NotificationEvent>,
    commands: CommandSender<Command>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl NotificationServer {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &mut self,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let outcome = lock_state(&self.state).notify(
            app_name,
            replaces_id,
            app_icon,
            summary,
            body,
            &hints,
            expire_timeout,
            Instant::now(),
        );
        // F9 S1/S2: the center's history receives EVERY notification;
        // only the banner is gated by do-not-disturb.
        let _ = self
            .events
            .send(NotificationEvent::Received(outcome.notification.clone()));
        // A stack full past MAX_VISIBLE evicts its oldest entry: the daemon
        // closes it with the expiry reason and drops its banner.
        for evicted in &outcome.evicted {
            let _ = zbus::block_on(Self::notification_closed(
                &emitter,
                evicted.id,
                REASON_EXPIRED,
            ));
            let _ = self.events.send(NotificationEvent::Hide(evicted.id));
        }
        if outcome.shown {
            let _ = self.events.send(NotificationEvent::Show(outcome.notification.clone()));
            let _ = self.commands.send(Command::Wake);
        }
        outcome.notification.id
    }

    fn close_notification(&mut self, id: u32) {
        let _ = self.commands.send(Command::Close {
            id,
            reason: REASON_CLOSED,
        });
    }

    fn get_capabilities(&self) -> Vec<String> {
        capabilities()
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "oh-shell".to_string(),
            "oh-shell".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
            "1.2".to_string(),
        )
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

/// Spawns the notification worker and returns the command sender used by the
/// UI (dismiss clicks). While another daemon owns the name, the thread watches
/// for its exit and takes the name over without a shell restart.
pub fn spawn(events: Sender<NotificationEvent>) -> CommandSender<Command> {
    let (commands, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Err(err) = serve(events, receiver) {
            eprintln!("oh-shell notifications: {err:#}");
        }
    });
    commands
}

fn serve(events: Sender<NotificationEvent>, commands: Receiver<Command>) -> Result<()> {
    let connection = Connection::session().context("connect to the session bus")?;
    let mut claimed = claim(&connection);
    if !claimed {
        // Another daemon (mako, dunst, …) owns the name: watch the bus
        // driver for its exit and claim the name the moment it frees.
        // Event-driven — one signal subscription, no idle timers (T14).
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .add_arg(SERVICE)?
            .build();
        let mut watch = MessageIterator::for_match_rule(rule, &connection, Some(1))
            .context("watch org.freedesktop.Notifications ownership")?;
        eprintln!(
            "oh-shell notifications: {SERVICE} is already owned; taking over when it frees"
        );
        // One immediate retry closes the claim→subscribe race: the owner
        // may have exited between the failed claim and the subscription.
        claimed = claim(&connection);
        while !claimed {
            let message = match watch.next() {
                Some(Ok(message)) => message,
                Some(Err(err)) => {
                    return Err(err).context("watch the notification name's owner");
                }
                None => return Ok(()), // the connection is gone; nothing to watch
            };
            let Some(changed) = NameOwnerChanged::from_message(message) else {
                continue;
            };
            let Ok(args) = changed.args() else { continue };
            let new_owner = args
        .new_owner
        .as_ref()
        .map(|name| name.to_string())
        .unwrap_or_default();
            if name_freed(&args.name, &new_owner) {
                claimed = claim(&connection);
            }
        }
    }

    let state = Arc::new(Mutex::new(DaemonState::default()));
    let (command_tx, command_rx) = std::sync::mpsc::channel();
    let server = NotificationServer {
        state: state.clone(),
        events: events.clone(),
        commands: command_tx,
    };
    connection
        .object_server()
        .at(PATH, server)
        .context("serve org.freedesktop.Notifications")?;

    loop {
        let now = Instant::now();
        let wait = lock_state(&state)
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(now));
        let received = match wait {
            Some(wait) => command_rx.recv_timeout(wait).map_err(Some),
            None => command_rx.recv().map_err(|_| None),
        };

        match received {
            Ok(Command::Wake) => {}
            Ok(Command::SetDnd(on)) => {
                lock_state(&state).set_dnd(on);
            }
            Ok(Command::Close { id, reason }) => {
                if let Some(notification) = lock_state(&state).close(id) {
                    emit_closed(&connection, notification.id, reason);
                    if events
                        .send(NotificationEvent::Hide(notification.id))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            Ok(Command::Dismiss(id)) => {
                if let Some(notification) = lock_state(&state).close(id) {
                    emit_closed(&connection, notification.id, REASON_DISMISSED);
                    if events
                        .send(NotificationEvent::Hide(notification.id))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            Err(Some(RecvTimeoutError::Timeout)) => {
                for expired in lock_state(&state).expire(Instant::now()) {
                    emit_closed(&connection, expired.id, REASON_EXPIRED);
                    if events.send(NotificationEvent::Hide(expired.id)).is_err() {
                        break;
                    }
                }
            }
            Err(Some(RecvTimeoutError::Disconnected)) | Err(None) => break,
        }
    }
    Ok(())
}

fn emit_closed(connection: &Connection, id: u32, reason: u32) {
    if let Err(err) = connection.emit_signal(
        None::<&str>,
        PATH,
        INTERFACE,
        "NotificationClosed",
        &(id, reason),
    ) {
        eprintln!("oh-shell notifications: cannot emit NotificationClosed: {err:#}");
    }
}

/// One claim attempt of the daemon name: `DoNotQueue`, never a replace —
/// `true` when this connection now serves the name.
fn claim(connection: &Connection) -> bool {
    match connection.request_name_with_flags(SERVICE, RequestNameFlags::DoNotQueue.into()) {
        Ok(reply) => role_from_reply(reply) == Role::Daemon,
        Err(err) => {
            eprintln!("oh-shell notifications: claim failed: {err:#}");
            false
        }
    }
}

/// Whether a `NameOwnerChanged` signal means the notification name just
/// freed and the takeover must retry: only the watched name with an EMPTY
/// new owner counts (a name appearing or changing hands never does).
pub fn name_freed(name: &str, new_owner: &str) -> bool {
    name == SERVICE && new_owner.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{Structure, Value};

    fn hint(level: u8) -> HashMap<String, OwnedValue> {
        let mut hints = HashMap::new();
        hints.insert(
            "urgency".to_string(),
            OwnedValue::try_from(Value::from(level)).expect("owned value"),
        );
        hints
    }

    #[test]
    fn role_resolution_never_steals_an_owned_daemon() {
        assert_eq!(role_from_reply(RequestNameReply::PrimaryOwner), Role::Daemon);
        assert_eq!(role_from_reply(RequestNameReply::AlreadyOwner), Role::Daemon);
        assert_eq!(role_from_reply(RequestNameReply::Exists), Role::Skip);
        assert_eq!(role_from_reply(RequestNameReply::InQueue), Role::Skip);
    }

    #[test]
    fn timeout_semantics_are_positive_ms_or_five_seconds() {
        assert_eq!(timeout_for(1500), Duration::from_millis(1500));
        assert_eq!(timeout_for(1), Duration::from_millis(1));
        assert_eq!(timeout_for(0), Duration::from_secs(5));
        assert_eq!(timeout_for(-1), Duration::from_secs(5));
        assert_eq!(timeout_for(-500), Duration::from_secs(5));
    }

    #[test]
    fn urgency_hint_is_typed_with_a_normal_fallback() {
        assert_eq!(urgency_from_hints(&hint(0)), Urgency::Low);
        assert_eq!(urgency_from_hints(&hint(1)), Urgency::Normal);
        assert_eq!(urgency_from_hints(&hint(2)), Urgency::Critical);
        assert_eq!(urgency_from_hints(&hint(9)), Urgency::Normal);
        assert_eq!(urgency_from_hints(&HashMap::new()), Urgency::Normal);

        let mut wrong = HashMap::new();
        wrong.insert(
            "urgency".to_string(),
            OwnedValue::try_from(Value::from("high")).expect("owned value"),
        );
        assert_eq!(urgency_from_hints(&wrong), Urgency::Normal);
    }

    #[test]
    fn dnd_gates_banners_but_critical_bypasses() {
        let now = Instant::now();
        let mut state = DaemonState::default();
        assert!(!state.dnd(), "DND starts off");

        state.set_dnd(true);
        let normal_outcome = state.notify("app", 0, "", "quiet", "", &HashMap::new(), 0, now);
        assert!(!normal_outcome.shown, "DND suppresses normal banners");
        assert!(state.visible().is_empty(), "no banner deadline under DND");
        assert_eq!(normal_outcome.notification.summary, "quiet", "the notification still exists");

        let critical_hints = hint(2);
        let critical_outcome =
            state.notify("app", 0, "", "wake up", "", &critical_hints, 0, now);
        assert!(critical_outcome.shown, "critical urgency bypasses DND");
        assert_eq!(state.visible().len(), 1);
        assert_eq!(critical_outcome.notification.summary, "wake up");

        state.set_dnd(false);
        assert!(!state.dnd());
        let back_outcome = state.notify("app", 0, "", "back", "", &HashMap::new(), 0, now);
        assert!(back_outcome.shown, "turning DND off restores banners");
    }

    #[test]
    fn notify_respects_replaces_id_and_expires_at_the_deadline() {
        let now = Instant::now();
        let mut state = DaemonState::default();

        let first_outcome = state.notify("app", 0, "", "one", "body", &HashMap::new(), 1000, now);
        let first = &first_outcome.notification;
        assert_eq!(first.id, 1);
        assert_eq!(first.timeout, Some(Duration::from_millis(1000)));
        assert!(first_outcome.shown, "no DND: the banner shows");
        assert_eq!(state.next_deadline(), Some(now + Duration::from_millis(1000)));
        assert!(state.expire(now + Duration::from_millis(999)).is_empty());

        let replaced_outcome =
            state.notify("app", first.id, "", "two", "", &HashMap::new(), 2000, now);
        assert_eq!(replaced_outcome.notification.id, first.id, "replaces_id is reused");
        assert!(replaced_outcome.shown);
        assert_eq!(state.visible().len(), 1, "the replace stays one entry");
        assert_eq!(state.visible()[0].summary, "two");

        let next_outcome = state.notify("app", 0, "", "three", "", &HashMap::new(), 0, now);
        assert_ne!(next_outcome.notification.id, first.id);
        assert!(next_outcome.shown);
        assert_eq!(next_outcome.notification.timeout, Some(DEFAULT_TIMEOUT));

        let expired = state.expire(now + DEFAULT_TIMEOUT);
        assert_eq!(expired.len(), 2, "both timed entries leave together");
        assert!(state.visible().is_empty());
    }

    #[test]
    fn the_visible_stack_is_bounded_and_evicts_the_oldest() {
        let now = Instant::now();
        let mut state = DaemonState::default();
        let mut ids = Vec::new();
        for index in 0..MAX_VISIBLE {
            let outcome =
                state.notify("app", 0, "", &format!("n{index}"), "", &HashMap::new(), 0, now);
            assert!(outcome.shown);
            ids.push(outcome.notification.id);
        }
        assert_eq!(state.visible().len(), MAX_VISIBLE);

        // One past the bound: the oldest visible entry leaves with the
        // eviction the caller closes.
        let newest = state.notify("app", 0, "", "newest", "", &HashMap::new(), 0, now);
        assert!(newest.shown);
        assert_eq!(newest.evicted.len(), 1, "the oldest left as an eviction");
        assert_eq!(newest.evicted[0].summary, "n0");
        let visible = state.visible();
        assert_eq!(visible.len(), MAX_VISIBLE);
        assert_eq!(visible[0].summary, "n1", "the oldest left");
        assert_eq!(visible.last().expect("newest").summary, "newest");

        // Every id stays closeable wherever it sits; the evicted id is gone.
        assert!(state.close(ids[0]).is_none(), "the evicted id is gone");
        assert_eq!(state.visible().len(), MAX_VISIBLE, "a failed close evicts nothing");
        assert_eq!(state.close(ids[1]).map(|n| n.summary), Some("n1".to_string()));
        assert_eq!(state.visible().len(), MAX_VISIBLE - 1);
    }

    #[test]
    fn urgency_expiry_critical_is_sticky_low_is_shorter() {
        let now = Instant::now();
        let mut state = DaemonState::default();

        let critical = state.notify("app", 0, "", "critical", "", &hint(2), 0, now);
        assert_eq!(critical.notification.timeout, None, "critical never expires");
        let low = state.notify("app", 0, "", "low", "", &hint(0), 0, now);
        assert_eq!(low.notification.timeout, Some(LOW_TIMEOUT));
        let normal = state.notify("app", 0, "", "normal", "", &HashMap::new(), 0, now);
        assert_eq!(normal.notification.timeout, Some(DEFAULT_TIMEOUT));

        // A positive client timeout still wins for low and normal.
        let low_custom = state.notify("app", 0, "", "low2", "", &hint(0), 1200, now);
        assert_eq!(low_custom.notification.timeout, Some(Duration::from_millis(1200)));

        // The deadline bookkeeping: only the timed entries arm wakeups; a
        // critical-only stack never expires on its own.
        assert_eq!(state.next_deadline().is_some(), true);
        let after_all_timed = now + DEFAULT_TIMEOUT + Duration::from_millis(1);
        let expired = state.expire(after_all_timed);
        assert_eq!(expired.len(), 3, "low, low-custom and normal leave");
        assert_eq!(state.visible().len(), 1, "the critical stays");
        assert_eq!(state.visible()[0].summary, "critical");
        assert_eq!(state.next_deadline(), None, "no timer for the sticky one");

        // Dismiss still clears it.
        let id = state.visible()[0].id;
        assert_eq!(state.close(id).map(|n| n.summary), Some("critical".to_string()));
        assert!(state.visible().is_empty());
    }

    #[test]
    fn close_removes_any_visible_id() {
        let now = Instant::now();
        let mut state = DaemonState::default();
        let first = state.notify("app", 0, "", "one", "", &HashMap::new(), 0, now).notification;
        let second = state.notify("app", 0, "", "two", "", &HashMap::new(), 0, now).notification;
        assert_eq!(state.close(first.id + 999), None);
        assert_eq!(state.close(first.id).map(|n| n.summary), Some("one".to_string()));
        assert_eq!(state.visible().len(), 1);
        assert_eq!(state.close(second.id).map(|n| n.summary), Some("two".to_string()));
        assert!(state.visible().is_empty());
    }

    #[test]
    fn a_freed_name_retries_the_takeover_and_a_new_owner_never_does() {
        assert!(name_freed(SERVICE, ""), "the daemon exited: retry");
        assert!(!name_freed(SERVICE, "mako"), "the name changed hands");
        assert!(!name_freed("org.other.Name", ""), "a different name freed");
    }

    /// One `(iiibiiay)` image hint, ARGB32 little-endian (B, G, R, A).
    fn image_hint(width: u32, height: u32, pixel: [u8; 4]) -> OwnedValue {
        let mut data: Vec<u8> = Vec::new();
        for _ in 0..height {
            for _ in 0..width {
                data.extend_from_slice(&pixel);
            }
        }
        let structure = Structure::from((
            width as i32,
            height as i32,
            (width as usize * 4) as i32,
            true,
            8 as i32,
            4 as i32,
            data,
        ));
        OwnedValue::try_from(Value::from(structure)).expect("owned value")
    }

    #[test]
    fn image_hints_decode_bounded_and_rgba() {
        let mut hints = HashMap::new();
        hints.insert("image-data".to_string(), image_hint(2, 1, [10, 20, 30, 255]));
        let image = image_from_hints(&hints).expect("decoded");
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.rgba, vec![30, 20, 10, 255, 30, 20, 10, 255], "BGRA → RGBA");

        // An oversized source downsamples to the bound; nothing decodes
        // past IMAGE_MAX per side.
        let mut hints = HashMap::new();
        hints.insert("image-data".to_string(), image_hint(96, 160, [1, 2, 3, 255]));
        let image = image_from_hints(&hints).expect("decoded");
        assert_eq!(image.width.max(image.height), IMAGE_MAX);
        assert_eq!(image.rgba.len(), (image.width * image.height * 4) as usize);

        // A fitting source stays 1:1 and the alternate key spellings work.
        let mut hints = HashMap::new();
        hints.insert("icon_data".to_string(), image_hint(48, 32, [9, 8, 7, 128]));
        let image = image_from_hints(&hints).expect("decoded");
        assert_eq!((image.width, image.height), (48, 32));
    }

    #[test]
    fn malformed_image_hints_yield_nothing() {
        assert_eq!(image_from_hints(&HashMap::new()), None, "no hint, no image");

        // A non-structure value, a wrong field count, zero dimensions,
        // unsupported bit depth and a truncated buffer all reject.
        let mut hints = HashMap::new();
        hints.insert("image-data".to_string(), OwnedValue::from(7));
        assert_eq!(image_from_hints(&hints), None);

        let mut hints = HashMap::new();
        hints.insert(
            "image-data".to_string(),
            OwnedValue::try_from(Value::from(vec![Value::from(1 as i32)])).expect("owned"),
        );
        assert_eq!(image_from_hints(&hints), None);

        let mut hints = HashMap::new();
        hints.insert("image-data".to_string(), image_hint(0, 10, [1, 2, 3, 255]));
        assert_eq!(image_from_hints(&hints), None, "zero width");

        let mut hints = HashMap::new();
        // bits != 8 is a preview: not decodable here.
        let preview = Structure::from((
            8 as i32,
            8 as i32,
            32 as i32,
            true,
            16 as i32,
            4 as i32,
            vec![1u8; 8 * 8 * 4],
        ));
        hints.insert(
            "image-data".to_string(),
            OwnedValue::try_from(Value::from(preview)).expect("owned"),
        );
        assert_eq!(image_from_hints(&hints), None, "a preview is not decoded");

        // A wrong field count (the plain `Value::from(Vec<Value>)` form
        // arrives as a generic array, not the 7-field structure).
        let mut hints = HashMap::new();
        hints.insert(
            "image-data".to_string(),
            OwnedValue::try_from(Value::from(vec![Value::from(1 as i32)])).expect("owned"),
        );
        assert_eq!(image_from_hints(&hints), None);
    }

    #[test]
    fn capabilities_advertise_only_what_v1_implements() {
        assert_eq!(capabilities(), vec!["body".to_string()]);
    }
}
