//! Minimal `org.freedesktop.Notifications` daemon (F2 T5, spec S4).
//!
//! [`spawn`] starts a blocking D-Bus worker in its own thread, mirroring the
//! tray client: notification events are pushed as typed
//! [`NotificationEvent`]s into the calloop channel, never polled. The daemon
//! name is claimed with `DoNotQueue` only when it is free; when dunst, mako or
//! any other daemon already owns it, the worker logs and exits so a running
//! setup is never stolen.
//!
//! v1 shows one banner at a time (a newer notification replaces the visible
//! one and `replaces_id` is honoured). Expiry is owned by the worker: the
//! serve loop sleeps until the current notification's deadline, emits
//! `NotificationClosed` and pushes [`NotificationEvent::Hide`]. A click sends
//! [`Command::Dismiss`], which emits the same signal with reason 2.
//!
//! Deferred (documented, not advertised in `GetCapabilities`): action buttons
//! and `ActionInvoked`, image hints, persistence across daemon restarts, and
//! queueing more than one notification.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender as CommandSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use calloop::channel::Sender;
use zbus::blocking::Connection;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::zvariant::OwnedValue;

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

/// One notification shown by the banner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    /// How long the banner stays visible.
    pub timeout: Duration,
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

#[derive(Clone, Debug)]
struct LiveNotification {
    notification: Notification,
    deadline: Instant,
}

/// Bookkeeping behind the daemon interface, free of D-Bus types so the state
/// transitions can be unit tested without a bus.
#[derive(Debug)]
pub struct DaemonState {
    current: Option<LiveNotification>,
    next_id: u32,
    /// Do-not-disturb: new banners are suppressed EXCEPT critical urgency
    /// (mako/dunst standard); history is unaffected (F9 S2).
    dnd: bool,
}

impl Default for DaemonState {
    fn default() -> Self {
        Self { current: None, next_id: 1, dnd: false }
    }
}

impl DaemonState {
    /// Apply a `Notify` call at `now`; returns the notification to display.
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
    ) -> (Notification, bool) {
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            id
        };
        // Keep future generated ids from colliding with a reused client id.
        self.next_id = self.next_id.max(id.saturating_add(1).max(1));

        let timeout = timeout_for(expire_timeout);
        let notification = Notification {
            id,
            app_name: app_name.to_string(),
            app_icon: app_icon.to_string(),
            summary: summary.to_string(),
            body: body.to_string(),
            urgency: urgency_from_hints(hints),
            timeout,
        };
        // F9 S2: under DND only critical urgency shows a banner — but the
        // caller still gets the notification (the Received event carries
        // it to the center's history either way).
        let show = !self.dnd || notification.urgency == Urgency::Critical;
        if show {
            self.current = Some(LiveNotification {
                notification: notification.clone(),
                deadline: now + timeout,
            });
        }
        (notification, show)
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

    /// Deadline of the visible notification, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.current.as_ref().map(|live| live.deadline)
    }

    /// The visible notification, if any.
    #[cfg(test)]
    pub fn current(&self) -> Option<&Notification> {
        self.current.as_ref().map(|live| &live.notification)
    }

    /// Remove the current notification when its deadline has passed.
    pub fn expire(&mut self, now: Instant) -> Option<Notification> {
        if self
            .current
            .as_ref()
            .is_some_and(|live| live.deadline <= now)
        {
            self.current.take().map(|live| live.notification)
        } else {
            None
        }
    }

    /// Remove the current notification when it matches `id`.
    pub fn close(&mut self, id: u32) -> Option<Notification> {
        if self
            .current
            .as_ref()
            .is_some_and(|live| live.notification.id == id)
        {
            self.current.take().map(|live| live.notification)
        } else {
            None
        }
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
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let (notification, show) = lock_state(&self.state).notify(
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
            .send(NotificationEvent::Received(notification.clone()));
        if show {
            let _ = self.events.send(NotificationEvent::Show(notification.clone()));
            let _ = self.commands.send(Command::Wake);
        }
        notification.id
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
/// UI (dismiss clicks). The thread exits quietly when another daemon owns the
/// name.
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
    let reply = connection
        .request_name_with_flags(SERVICE, RequestNameFlags::DoNotQueue.into())
        .context("request org.freedesktop.Notifications name")?;
    if role_from_reply(reply) == Role::Skip {
        eprintln!(
            "oh-shell notifications: {SERVICE} is already owned; leaving the running daemon alone"
        );
        return Ok(());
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
                if let Some(notification) = lock_state(&state).expire(Instant::now()) {
                    emit_closed(&connection, notification.id, REASON_EXPIRED);
                    if events
                        .send(NotificationEvent::Hide(notification.id))
                        .is_err()
                    {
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

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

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
        let (normal, shown) = state.notify("app", 0, "", "quiet", "", &HashMap::new(), 0, now);
        assert!(!shown, "DND suppresses normal banners");
        assert!(state.current().is_none(), "no banner deadline under DND");
        assert_eq!(normal.summary, "quiet", "the notification still exists");

        let critical_hints = hint(2);
        let (critical, shown) =
            state.notify("app", 0, "", "wake up", "", &critical_hints, 0, now);
        assert!(shown, "critical urgency bypasses DND");
        assert!(state.current().is_some());
        assert_eq!(critical.summary, "wake up");

        state.set_dnd(false);
        assert!(!state.dnd());
        let (_, shown) = state.notify("app", 0, "", "back", "", &HashMap::new(), 0, now);
        assert!(shown, "turning DND off restores banners");
    }

    #[test]
    fn notify_respects_replaces_id_and_expires_at_the_deadline() {
        let now = Instant::now();
        let mut state = DaemonState::default();

        let (first, shown) = state.notify("app", 0, "", "one", "body", &HashMap::new(), 1000, now);
        assert_eq!(first.id, 1);
        assert_eq!(first.timeout, Duration::from_millis(1000));
        assert!(shown, "no DND: the banner shows");
        assert_eq!(state.next_deadline(), Some(now + Duration::from_millis(1000)));
        assert_eq!(state.expire(now + Duration::from_millis(999)), None);

        let (replaced, shown) =
            state.notify("app", first.id, "", "two", "", &HashMap::new(), 2000, now);
        assert_eq!(replaced.id, first.id, "replaces_id is reused");
        assert!(shown);
        assert_eq!(state.current().map(|n| n.summary.as_str()), Some("two"));

        let (next, shown) = state.notify("app", 0, "", "three", "", &HashMap::new(), 0, now);
        assert_ne!(next.id, first.id);
        assert_eq!(next.timeout, DEFAULT_TIMEOUT);

        let expired = state.expire(now + DEFAULT_TIMEOUT).expect("expired");
        assert_eq!(expired.id, next.id);
        assert_eq!(state.current(), None);
    }

    #[test]
    fn close_only_matches_the_current_id() {
        let now = Instant::now();
        let mut state = DaemonState::default();
        let notification =
            state.notify("app", 0, "", "one", "", &HashMap::new(), 0, now).0;
        assert_eq!(state.close(notification.id + 1), None);
        assert_eq!(state.close(notification.id), Some(notification));
        assert_eq!(state.current(), None);
    }

    #[test]
    fn capabilities_advertise_only_what_v1_implements() {
        assert_eq!(capabilities(), vec!["body".to_string()]);
    }
}
