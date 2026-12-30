//! SNI system-tray integration (F2 T1/T4b, specs S2/S3).
//!
//! [`watch`] is a blocking loop meant to run in its own `std::thread`, mirroring
//! the niri event-stream pattern in `main`: D-Bus events are pushed as typed
//! [`TrayEvent`]s into the calloop channel, never polled.
//!
//! Each connection resolves its role first. If `org.kde.StatusNotifierWatcher`
//! is unowned, this process claims it (never stealing an existing owner),
//! serves the watcher interface, and acts as its own host. Otherwise it is a
//! StatusNotifierHost: it owns `org.kde.StatusNotifierHost-<pid>`, registers
//! that name with the existing watcher, snapshots `RegisteredStatusNotifierItems`,
//! and follows the watcher's Registered/Unregistered signals plus each item's
//! `New*` signals. Both roles feed the same [`TrayEvent`] stream.
//!
//! Ownership can change in either direction (kded6 appearing or leaving), so
//! every session re-resolves its role and carries the known items across: an
//! application registers once and is not required to re-register with a new
//! watcher. When this process becomes the watcher it seeds its own watcher
//! state from those items; when it becomes a client again it merges live items
//! into the new watcher's snapshot. Duplicate registrations of the same
//! `(owner, path)` retire the old key before the new one is shown. Watcher death
//! or a bus error reconnects with bounded exponential backoff, and repeated
//! identical failures are logged once.
//!
//! Bounded coverage: item disappearance is detected from the bus-visible
//! `NameOwnerChanged` for either the item's well-known name or its unique owner
//! (the watcher-visible equivalent of `NameLost`), and name hand-offs are
//! re-resolved. D-Bus has no way to enumerate SNI items that never registered
//! with any watcher, so an app that appeared while no watcher existed is only
//! picked up when it registers (or when a watcher it registered with is
//! snapshotted). Tooltips and SVG icons remain out of v1 scope. Each item also
//! exposes its SNI `Menu` object path, which `menu.rs` turns into the right-click
//! context menu.
//!
//! No tokio runtime is involved: zbus is built with its `async-io` runtime and
//! this module only uses the blocking API.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use calloop::channel::Sender;
use zbus::blocking::{Connection, MessageIterator};
use zbus::blocking::fdo::DBusProxy;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::message::Type;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;
use zbus::MatchRule;

use crate::icons::IconPixmap;

/// Well-known name of the SNI watcher.
pub const WATCHER_SERVICE: &str = "org.kde.StatusNotifierWatcher";
/// Object path of the SNI watcher.
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
/// Interface implemented by the SNI watcher.
pub const WATCHER_INTERFACE: &str = "org.kde.StatusNotifierWatcher";
/// Interface implemented by every SNI item.
pub const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
/// Default object path of an SNI item.
pub const ITEM_PATH: &str = "/StatusNotifierItem";
/// Standard D-Bus properties interface.
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Prefix of the well-known name a StatusNotifierHost owns.
pub const HOST_SERVICE_PREFIX: &str = "org.kde.StatusNotifierHost-";

/// Subset of `org.kde.StatusNotifierWatcher` used by the host.
#[zbus::proxy(
    interface = "org.kde.StatusNotifierWatcher",
    default_service = "org.kde.StatusNotifierWatcher",
    default_path = "/StatusNotifierWatcher"
)]
trait StatusNotifierWatcher {
    fn register_status_notifier_host(&self, service: &str) -> zbus::Result<()>;

    #[zbus(property, name = "RegisteredStatusNotifierItems")]
    fn registered_items(&self) -> zbus::Result<Vec<String>>;
}

/// Typed events pushed to the parent's calloop channel.
#[derive(Clone, Debug, PartialEq)]
pub enum TrayEvent {
    /// Full snapshot, sent on connect and after every reconnect.
    Started(Vec<TrayItem>),
    /// A new item registered with the watcher.
    Added(TrayItem),
    /// An item disappeared. The string is the watcher registration key
    /// (`TrayItem::key`), exactly as reported by `RegisteredItems`.
    Removed(String),
    /// An existing item re-published its properties (`NewIcon`, `NewTitle`,
    /// `NewStatus`, ...).
    Updated(TrayItem),
}

/// SNI `Status` property.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayStatus {
    Active,
    Passive,
    NeedsAttention,
    #[default]
    Unknown,
}

impl TrayStatus {
    /// Parse the SNI string form; unknown values are preserved as [`Self::Unknown`].
    pub fn parse(text: &str) -> Self {
        match text {
            "Active" => Self::Active,
            "Passive" => Self::Passive,
            "NeedsAttention" => Self::NeedsAttention,
            _ => Self::Unknown,
        }
    }
}

/// One resolved SNI item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayItem {
    /// Registration string from the watcher; identity used by [`TrayEvent::Removed`].
    pub key: String,
    /// Bus name used to reach the item (may be a well-known name).
    pub service: String,
    /// Unique bus name that actually owns `service`; used to correlate signals.
    pub owner: String,
    /// Object path of the item.
    pub path: String,
    /// SNI `Id` property.
    pub id: String,
    /// SNI `Title` property.
    pub title: String,
    /// SNI `Status` property.
    pub status: TrayStatus,
    /// SNI `IconPixmap` property, already converted to straight RGBA.
    pub icon_pixmap: Vec<IconPixmap>,
    /// SNI `IconName` property.
    pub icon_name: String,
    /// SNI `Menu` property: object path of this item's DBusMenu, if it has one.
    pub menu: Option<String>,
}

/// Raw, typed view of the SNI properties we consume.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemProperties {
    pub id: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub icon_name: Option<String>,
    /// `Menu` object path. The SNI spec types it `o`, but some apps send `s`.
    pub menu: Option<String>,
    /// `(width, height, argb32-network-order bytes)` as received from D-Bus.
    pub icon_pixmap: Vec<(i32, i32, Vec<u8>)>,
}

impl ItemProperties {
    /// Type a `GetAll(org.kde.StatusNotifierItem)` property map.
    ///
    /// Missing or wrongly typed properties degrade to their defaults instead of
    /// dropping the whole item: tray apps are notoriously sloppy about the
    /// optional ones.
    pub fn from_map(map: &HashMap<String, OwnedValue>) -> Self {
        Self {
            id: string_property(map, "Id"),
            title: string_property(map, "Title"),
            status: string_property(map, "Status"),
            icon_name: string_property(map, "IconName"),
            menu: path_property(map, "Menu"),
            icon_pixmap: pixmap_property(map),
        }
    }

    /// Build the public item, falling back to the bus name for a missing `Id`.
    pub fn into_item(self, key: String, service: String, owner: String, path: String) -> TrayItem {
        TrayItem {
            id: self.id.unwrap_or_else(|| service.clone()),
            title: self.title.unwrap_or_default(),
            status: TrayStatus::parse(self.status.as_deref().unwrap_or_default()),
            icon_pixmap: self
                .icon_pixmap
                .iter()
                .filter_map(|(w, h, data)| parse_argb_pixmap(*w, *h, data))
                .collect(),
            icon_name: self.icon_name.unwrap_or_default(),
            menu: self.menu,
            key,
            service,
            owner,
            path,
        }
    }
}

/// Convert one SNI `(iiay)` pixmap to straight RGBA.
///
/// The wire format is 32-bit ARGB in network byte order (`[A, R, G, B]`). The
/// array length is `height * rowstride`, and `rowstride` is only implied, so it
/// is derived from the buffer length; rows may be padded beyond `width * 4`.
/// Returns `None` for non-positive dimensions or a buffer too short/padded.
pub fn parse_argb_pixmap(width: i32, height: i32, data: &[u8]) -> Option<IconPixmap> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let width = width as usize;
    let height = height as usize;
    let row_bytes = width * 4;
    if data.len() < row_bytes * height {
        return None;
    }
    let rowstride = data.len() / height;
    if rowstride < row_bytes {
        return None;
    }

    let mut rgba = Vec::with_capacity(row_bytes * height);
    for y in 0..height {
        let row = &data[y * rowstride..y * rowstride + row_bytes];
        for pixel in row.chunks_exact(4) {
            // ARGB32, big endian: alpha first, then red, green, blue.
            rgba.extend_from_slice(&[pixel[1], pixel[2], pixel[3], pixel[0]]);
        }
    }
    IconPixmap::new(width as u32, height as u32, rgba)
}

/// Parse a `RegisterStatusNotifierItem` argument into `(key, service, path)`.
///
/// The SNI argument may be a well-known name, a unique name, or an object path.
/// A leading path is resolved against the caller's unique name, exactly like
/// KDE's watcher does: `:1.33` + `/StatusNotifierItem` becomes
/// `:1.33/StatusNotifierItem`. When no path is present the item lives at
/// [`ITEM_PATH`].
///
/// `key` is the exact registration string stored in `RegisteredItems` and is
/// also the identity used by `StatusNotifierItemUnregistered`.
pub fn parse_item_registration(service: &str, sender: &str) -> Option<(String, String, String)> {
    let service = service.trim();
    if service.is_empty() {
        return None;
    }
    let key = if service.starts_with('/') {
        if sender.is_empty() {
            return None;
        }
        format!("{sender}{service}")
    } else {
        service.to_string()
    };
    let (name, path) = parse_registration(&key)?;
    Some((key, name, path))
}

/// Parse a watcher `RegisteredItems` entry into `(service, object path)`.
///
/// Entries are either `:1.33` (default path) or `:1.33/StatusNotifierItem`.
pub fn parse_registration(entry: &str) -> Option<(String, String)> {
    let entry = entry.trim();
    if entry.is_empty() {
        return None;
    }
    match entry.split_once('/') {
        Some((service, rest)) if !service.is_empty() => {
            let path = if rest.is_empty() {
                ITEM_PATH.to_string()
            } else {
                format!("/{rest}")
            };
            Some((service.to_string(), path))
        }
        // A bare path has no owning service and cannot be resolved.
        Some(_) => None,
        None => Some((entry.to_string(), ITEM_PATH.to_string())),
    }
}

/// Bookkeeping behind `org.kde.StatusNotifierWatcher`.
///
/// Kept free of D-Bus types so the state transitions and property values can
/// be unit tested without a bus. Items are stored by their exact registration
/// key; hosts by the exact bus name they registered with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatcherState {
    items: Vec<String>,
    hosts: Vec<String>,
}

impl WatcherState {
    /// SNI protocol version exposed by this watcher.
    pub const PROTOCOL_VERSION: i32 = 0;

    /// `RegisteredItems` property value.
    pub fn registered_items(&self) -> Vec<String> {
        self.items.clone()
    }

    /// `IsStatusNotifierHostRegistered` property value.
    pub fn is_status_notifier_host_registered(&self) -> bool {
        !self.hosts.is_empty()
    }

    /// `ProtocolVersion` property value.
    pub fn protocol_version(&self) -> i32 {
        Self::PROTOCOL_VERSION
    }

    /// Record an item registration; `true` when it was not already known.
    pub fn register_item(&mut self, key: impl Into<String>) -> bool {
        push_unique(&mut self.items, key.into())
    }

    /// Drop an item registration by exact key; `true` when it existed.
    pub fn unregister_item(&mut self, key: &str) -> bool {
        remove_value(&mut self.items, key)
    }

    /// Record a host registration; `true` when it was not already known.
    pub fn register_host(&mut self, service: impl Into<String>) -> bool {
        push_unique(&mut self.hosts, service.into())
    }

    /// Drop a host registration by exact bus name; `true` when it existed.
    pub fn unregister_host(&mut self, service: &str) -> bool {
        remove_value(&mut self.hosts, service)
    }

    /// Remove every item whose registration service is `name`.
    ///
    /// Used when a bus name vanishes. Returns the removed keys so the caller
    /// can emit `StatusNotifierItemUnregistered` for each one.
    pub fn remove_items_for_name(&mut self, name: &str) -> Vec<String> {
        let removed: Vec<String> = self
            .items
            .iter()
            .filter(|key| {
                parse_registration(key)
                    .map(|(service, _)| service == name)
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        for key in &removed {
            self.unregister_item(key);
        }
        removed
    }

    /// Remove every host registered under `name` (exact match).
    pub fn remove_hosts_for_name(&mut self, name: &str) -> bool {
        self.unregister_host(name)
    }
}

fn push_unique(values: &mut Vec<String>, value: String) -> bool {
    if values.iter().any(|existing| existing == &value) {
        return false;
    }
    values.push(value);
    true
}

fn remove_value(values: &mut Vec<String>, value: &str) -> bool {
    let before = values.len();
    values.retain(|existing| existing != value);
    values.len() != before
}

fn lock_state(state: &Arc<Mutex<WatcherState>>) -> MutexGuard<'_, WatcherState> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Server side of `org.kde.StatusNotifierWatcher`.
///
/// Methods only mutate bookkeeping and emit watcher signals; they never do a
/// blocking D-Bus read on the executor thread. The host loop resolves item
/// properties after receiving the watcher signals, so both roles feed the same
/// [`TrayEvent`] stream.
struct WatcherServer {
    state: Arc<Mutex<WatcherState>>,
}

impl WatcherServer {
    fn new(state: Arc<Mutex<WatcherState>>) -> Self {
        Self { state }
    }
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl WatcherServer {
    async fn register_status_notifier_item(
        &mut self,
        service: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        // A bare object path is resolved against the caller's unique name, not
        // this server's: the item belongs to the process that registered it.
        let sender = header
            .sender()
            .map(ToString::to_string)
            .unwrap_or_default();
        let Some((key, _, _)) = parse_item_registration(service, &sender) else {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "invalid StatusNotifierItem registration {service:?}"
            )));
        };
        let added = lock_state(&self.state).register_item(key.clone());
        if added {
            Self::status_notifier_item_registered(&emitter, key)
                .await
                .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        }
        Ok(())
    }

    async fn register_status_notifier_host(
        &mut self,
        service: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let service = service.trim();
        if service.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "empty StatusNotifierHost name".to_string(),
            ));
        }
        let added = lock_state(&self.state).register_host(service);
        if added {
            Self::status_notifier_host_registered(&emitter)
                .await
                .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        }
        Ok(())
    }

    #[zbus(property, name = "RegisteredStatusNotifierItems")]
    fn registered_items(&self) -> Vec<String> {
        lock_state(&self.state).registered_items()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        lock_state(&self.state).is_status_notifier_host_registered()
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        lock_state(&self.state).protocol_version()
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Signal classification, kept pure so it can be unit tested without a bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalKind {
    WatcherRegistered,
    WatcherUnregistered,
    WatcherNameOwnerChanged,
    ItemChanged,
    Other,
}

/// Classify a signal by interface and member name.
pub fn classify_signal(interface: Option<&str>, member: Option<&str>) -> SignalKind {
    match (interface, member) {
        (Some(WATCHER_INTERFACE), Some("StatusNotifierItemRegistered")) => {
            SignalKind::WatcherRegistered
        }
        (Some(WATCHER_INTERFACE), Some("StatusNotifierItemUnregistered")) => {
            SignalKind::WatcherUnregistered
        }
        (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
            SignalKind::WatcherNameOwnerChanged
        }
        (Some(ITEM_INTERFACE), Some(member)) if member.starts_with("New") => {
            SignalKind::ItemChanged
        }
        _ => SignalKind::Other,
    }
}

/// Bounded exponential reconnect backoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backoff {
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
    pub fn new(min: Duration, max: Duration) -> Self {
        let max = max.max(min);
        Self {
            current: min,
            min,
            max,
        }
    }

    /// Return the delay for this attempt and grow the next one.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.current;
        self.current = delay.saturating_mul(2).min(self.max);
        delay
    }

    /// Start over after a successful connection.
    pub fn reset(&mut self) {
        self.current = self.min;
    }
}

/// Which side of the SNI watcher this connection plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// We own `org.kde.StatusNotifierWatcher`: serve it and act as its host.
    Watcher,
    /// Another process owns the watcher: register as a plain host client.
    Client,
}

/// Map a `RequestName` reply to a role.
///
/// Only an unowned name is claimed (`DoNotQueue`, never `ReplaceExisting`),
/// so an existing watcher is always left untouched.
fn role_from_reply(reply: RequestNameReply) -> Role {
    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => Role::Watcher,
        RequestNameReply::Exists | RequestNameReply::InQueue => Role::Client,
    }
}

/// Claim the watcher name if it is free, otherwise become a host client.
///
/// zbus maps the bus's `RequestName` reply `Exists` to `Error::NameTaken`
/// instead of returning it, so an owned name is a role, not a failure.
fn resolve_role(connection: &Connection) -> Result<Role> {
    // AllowReplacement lets a real watcher (kded6) take the name back cleanly;
    // DoNotQueue still means we never steal it from a live owner.
    let flags = RequestNameFlags::DoNotQueue | RequestNameFlags::AllowReplacement;
    match connection.request_name_with_flags(WATCHER_SERVICE, flags) {
        Ok(reply) => Ok(role_from_reply(reply)),
        Err(zbus::Error::NameTaken) => Ok(Role::Client),
        Err(err) => Err(err).context("request StatusNotifierWatcher name"),
    }
}

/// Why a connected session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Watcher ownership changed or the bus closed; reconnect.
    Reconnect,
    /// The parent's channel is closed; the worker can exit.
    Closed,
}

/// What a session learned, kept across reconnects.
///
/// Items survive a watcher hand-off: an application registers once and is not
/// required to re-register with a different watcher, so the next session seeds
/// itself from this list instead of starting empty.
#[derive(Default)]
struct Carry {
    items: Vec<TrayItem>,
    role: Option<Role>,
}

/// Well-known name this host owns: `org.kde.StatusNotifierHost-<pid>`.
fn host_service_name(pid: u32) -> String {
    format!("{HOST_SERVICE_PREFIX}{pid}")
}

/// Request the conventional host name, falling back to the connection's
/// unique name when it is already owned (a stale peer or a second instance).
fn request_host_service(connection: &Connection) -> String {
    let wanted = host_service_name(std::process::id());
    match connection.request_name_with_flags(wanted.as_str(), RequestNameFlags::DoNotQueue.into()) {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => wanted,
        _ => connection
            .unique_name()
            .map(ToString::to_string)
            .unwrap_or_default(),
    }
}

/// Blocking tray loop: connect, emit a snapshot, forward live events, and
/// reconnect on watcher death or bus errors until the event receiver is gone.
///
/// Meant to be spawned in a `std::thread` by the parent.
pub fn watch(events: Sender<TrayEvent>) -> Result<()> {
    let mut backoff = Backoff::default();
    let mut carry = Carry::default();
    let mut last_error: Option<String> = None;
    let stop = AtomicBool::new(false);
    loop {
        match watch_once(&events, &mut carry, &stop) {
            Ok(End::Closed) => return Ok(()),
            // A clean session (ownership changed) starts the backoff over;
            // only repeated failures grow it.
            Ok(End::Reconnect) => {
                backoff.reset();
                last_error = None;
            }
            Err(err) => {
                // One line per distinct failure: a watcher that keeps refusing
                // must not turn into a log flood while the backoff grows.
                let text = format!("{err:#}");
                if last_error.as_deref() != Some(text.as_str()) {
                    eprintln!("oh-shell tray: {text}");
                    last_error = Some(text);
                }
            }
        }
        let delay = backoff.next_delay();
        std::thread::sleep(delay);
    }
}

fn watch_once(events: &Sender<TrayEvent>, carry: &mut Carry, stop: &AtomicBool) -> Result<End> {
    let connection = Connection::session().context("connect to the session bus")?;
    observe_connection(&connection, events, carry, stop)
}

/// Run one connected session: resolve the role, publish a snapshot, then
/// follow signals until the watcher changes, the bus closes or `stop` is set.
///
/// Split from [`watch_once`] so tests can drive it against a private bus.
fn observe_connection(
    connection: &Connection,
    events: &Sender<TrayEvent>,
    carry: &mut Carry,
    stop: &AtomicBool,
) -> Result<End> {
    // Claim the watcher name only when it is free. If another process owns it,
    // we stay a plain host client and register with that watcher instead.
    let role = resolve_role(connection)?;
    let watcher_state = match role {
        Role::Watcher => {
            let state = Arc::new(Mutex::new(WatcherState::default()));
            connection
                .object_server()
                .at(WATCHER_PATH, WatcherServer::new(state.clone()))
                .context("serve org.kde.StatusNotifierWatcher")?;
            Some(state)
        }
        Role::Client => None,
    };

    let host = request_host_service(connection);
    let watcher = StatusNotifierWatcherProxyBlocking::new(connection)
        .context("create StatusNotifierWatcher proxy")?;
    // Host registration is advisory for what we consume: signals are broadcast
    // and the item list is a property, so a watcher that rejects the host call
    // must not send us into a retry loop with no tray at all.
    if let Err(err) = watcher.register_status_notifier_host(&host) {
        eprintln!("oh-shell tray: cannot register StatusNotifierHost {host}: {err:#}");
    }

    let watcher_owner = name_owner(connection, WATCHER_SERVICE).unwrap_or_default();

    // A single broad signal rule keeps this loop single-threaded: D-Bus match
    // rules cannot OR the watcher interface with the item interface, so we
    // filter in userspace by interface/member/path/owner. Install it before the
    // snapshot so registrations racing the snapshot are queued, not lost.
    let rule = MatchRule::builder().msg_type(Type::Signal).build();
    let mut signals = MessageIterator::for_match_rule(rule, connection, Some(256))
        .context("subscribe to session-bus signals")?;

    let mut items = Vec::new();
    let mut seen = HashSet::new();

    // When we serve the watcher, adopt the items we already know from the
    // previous session (they will not register again) and publish them through
    // our own watcher state so other hosts see them too.
    if let Some(state) = &watcher_state {
        for item in live_items(connection, &carry.items) {
            if seen.contains(&item.key) {
                continue;
            }
            match read_item(connection, &item.key, &item.service, &item.owner, &item.path) {
                Ok(fresh) => {
                    seen.insert(fresh.key.clone());
                    lock_state(state).register_item(fresh.key.clone());
                    items.push(fresh);
                }
                Err(_) => {}
            }
        }
    }

    match read_registered_items(connection, &watcher) {
        Ok(registered) => {
            let mut listed = HashSet::new();
            for entry in registered {
                if !listed.insert(entry.clone()) || seen.contains(&entry) {
                    continue;
                }
                match resolve_item(connection, &entry) {
                    Ok(item) => {
                        seen.insert(entry);
                        items = merge_items(items, vec![item]);
                    }
                    Err(err) => eprintln!("oh-shell tray: cannot resolve {entry}: {err:#}"),
                }
            }
        }
        Err(err) => {
            eprintln!("oh-shell tray: cannot read RegisteredStatusNotifierItems: {err:#}");
            // Keep showing live carried items: during an ownership hand-off the
            // old watcher can be gone before the bus processes its name release.
            for item in live_items(connection, &carry.items) {
                if seen.contains(&item.key) {
                    continue;
                }
                match read_item(connection, &item.key, &item.service, &item.owner, &item.path) {
                    Ok(fresh) => {
                        seen.insert(fresh.key.clone());
                        items = merge_items(items, vec![fresh]);
                    }
                    Err(_) => {}
                }
            }
        }
    }

    // A client that just lost the watcher name keeps live items the new
    // watcher does not know about; a client that reconnects to the same
    // watcher trusts its snapshot and drops anything unregistered meanwhile.
    if watcher_state.is_none() && carry.role == Some(Role::Watcher) {
        for item in live_items(connection, &carry.items) {
            if seen.contains(&item.key) {
                continue;
            }
            match read_item(connection, &item.key, &item.service, &item.owner, &item.path) {
                Ok(fresh) => {
                    seen.insert(fresh.key.clone());
                    items = merge_items(items, vec![fresh]);
                }
                Err(_) => {}
            }
        }
    }

    if !send(events, TrayEvent::Started(items.clone()))? {
        return Ok(End::Closed);
    }
    carry.items = items.clone();
    carry.role = Some(role);

    let mut end = End::Reconnect;
    while !stop.load(Ordering::Relaxed) {
        let Some(message) = signals.next() else {
            break;
        };
        let message = message.context("read session-bus signal")?;
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());

        match classify_signal(interface, member) {
            SignalKind::WatcherRegistered => {
                if !sender_is_watcher(&header, &watcher_owner) {
                    continue;
                }
                let Some(entry) = signal_arg::<String>(&message) else {
                    continue;
                };
                if seen.contains(&entry) {
                    continue;
                }
                match resolve_item(connection, &entry) {
                    Ok(item) => {
                        let replaced = adopt_item(&mut items, &mut seen, item, events)?;
                        if let (Some(state), Some(old)) = (&watcher_state, replaced) {
                            if lock_state(state).unregister_item(&old) {
                                emit_watcher_unregistered(connection, &old)?;
                            }
                        }
                    }
                    Err(err) => eprintln!("oh-shell tray: cannot resolve {entry}: {err:#}"),
                }
            }
            SignalKind::WatcherUnregistered => {
                if !sender_is_watcher(&header, &watcher_owner) {
                    continue;
                }
                let Some(entry) = signal_arg::<String>(&message) else {
                    continue;
                };
                remove_item(&mut items, &mut seen, &entry, events)?;
                if let Some(state) = &watcher_state {
                    lock_state(state).unregister_item(&entry);
                }
            }
            SignalKind::WatcherNameOwnerChanged => {
                let Some((name, old_owner, _new_owner)) = signal_arg::<(String, String, String)>(&message)
                else {
                    continue;
                };
                // The bus is authoritative: a queued NameOwnerChanged may
                // describe an owner that was already replaced (the host name is
                // reused across our own reconnects).
                let current = current_owner(connection, &name);
                if name == WATCHER_SERVICE {
                    if current.as_deref() != Some(watcher_owner.as_str()) {
                        end = End::Reconnect;
                        break;
                    }
                    continue;
                }
                if name == host {
                    if current.is_none() {
                        if let Some(state) = &watcher_state {
                            lock_state(state).remove_hosts_for_name(&name);
                        }
                    }
                    continue;
                }
                match current {
                    Some(owner) if owner != old_owner => {
                        // Well-known item name handed to a new process: refresh
                        // in place instead of dropping the icon.
                        let affected: Vec<TrayItem> = items
                            .iter()
                            .filter(|item| item.service == name || item.owner == old_owner)
                            .cloned()
                            .collect();
                        for item in affected {
                            match read_item(connection, &item.key, &item.service, &owner, &item.path) {
                                Ok(updated) => refresh_item(&mut items, updated, events)?,
                                Err(_) => {
                                    remove_item(&mut items, &mut seen, &item.key, events)?;
                                }
                            }
                        }
                    }
                    Some(_) => continue,
                    None => {
                        // The item's well-known name or its unique owner
                        // vanished. Remove every item matching either identity.
                        let vanished: Vec<String> = items
                            .iter()
                            .filter(|item| item.service == name || item.owner == name)
                            .map(|item| item.key.clone())
                            .collect();
                        for key in vanished {
                            remove_item(&mut items, &mut seen, &key, events)?;
                        }
                        if let Some(state) = &watcher_state {
                            let (removed, _) = {
                                let mut state = lock_state(state);
                                (
                                    state.remove_items_for_name(&name),
                                    state.remove_hosts_for_name(&name),
                                )
                            };
                            for key in removed {
                                emit_watcher_unregistered(connection, &key)?;
                            }
                        }
                    }
                }
            }
            SignalKind::ItemChanged => {
                let Some(owner) = header.sender().map(|name| name.as_str()) else {
                    continue;
                };
                let Some(path) = header.path().map(|path| path.as_str()) else {
                    continue;
                };
                let Some(current) = items
                    .iter()
                    .find(|item| item.owner == owner && item.path == path)
                    .cloned()
                else {
                    continue;
                };
                match read_item(connection, &current.key, &current.service, owner, path) {
                    Ok(updated) => refresh_item(&mut items, updated, events)?,
                    Err(err) => eprintln!("oh-shell tray: cannot refresh {}: {err:#}", current.key),
                }
            }
            SignalKind::Other => {}
        }
    }

    carry.items = items;
    carry.role = Some(role);
    Ok(end)
}

/// Items from `carry` whose owning service still exists on the bus.
fn live_items(connection: &Connection, carry: &[TrayItem]) -> Vec<TrayItem> {
    carry
        .iter()
        .filter(|item| current_owner(connection, &item.service).is_some())
        .cloned()
        .collect()
}

/// Append `extra` to `primary`, dropping repeated registration keys and
/// repeated `(owner, path)` identities. The first entry wins, so a watcher's
/// own snapshot keeps its key over a carried one for the same item.
fn merge_items(primary: Vec<TrayItem>, extra: Vec<TrayItem>) -> Vec<TrayItem> {
    let mut merged = Vec::new();
    let mut keys = HashSet::new();
    let mut identities = HashSet::new();
    for item in primary.into_iter().chain(extra) {
        if !keys.insert(item.key.clone()) {
            continue;
        }
        if !identities.insert((item.owner.clone(), item.path.clone())) {
            continue;
        }
        merged.push(item);
    }
    merged
}

/// Read the watcher's item list, tolerating an older peer that only exposes
/// the non-standard `RegisteredItems` property name.
fn read_registered_items(
    connection: &Connection,
    watcher: &StatusNotifierWatcherProxyBlocking<'_>,
) -> Result<Vec<String>> {
    match watcher.registered_items() {
        Ok(items) => Ok(items),
        Err(primary) => match read_string_array_property(
            connection,
            WATCHER_SERVICE,
            WATCHER_PATH,
            WATCHER_INTERFACE,
            "RegisteredItems",
        ) {
            Ok(items) => Ok(items),
            Err(_) => Err(primary).context("read RegisteredStatusNotifierItems"),
        },
    }
}

fn read_string_array_property(
    connection: &Connection,
    service: &str,
    path: &str,
    interface: &str,
    name: &str,
) -> Result<Vec<String>> {
    let reply = connection
        .call_method(
            Some(service),
            path,
            Some(PROPERTIES_INTERFACE),
            "Get",
            &(interface, name),
        )
        .with_context(|| format!("Get {interface}.{name} on {service}{path}"))?;
    let value = reply
        .body()
        .deserialize::<OwnedValue>()
        .with_context(|| format!("deserialize {interface}.{name}"))?;
    Vec::<String>::try_from(value)
        .map_err(|err| anyhow::anyhow!("{interface}.{name} is not a string array: {err}"))
}

/// Current unique owner of `name` on the bus, or `None` when it is unowned.
fn current_owner(connection: &Connection, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let dbus = DBusProxy::new(connection).ok()?;
    let bus_name = BusName::try_from(name).ok()?;
    if !dbus.name_has_owner(bus_name.clone()).unwrap_or(false) {
        return None;
    }
    dbus.get_name_owner(bus_name)
        .ok()
        .map(|owner| owner.to_string())
}

/// Watcher signals are only trusted from the process that currently owns the
/// watcher name.
fn sender_is_watcher(header: &zbus::message::Header<'_>, watcher_owner: &str) -> bool {
    header.sender().map(|sender| sender.as_str()) == Some(watcher_owner)
}

/// Insert or update one item, keeping the parent's list free of duplicates.
///
/// When the same `(owner, path)` arrives under a new registration key, the old
/// key is retired with a `Removed` event before the new `Added`: the parent
/// keys its icons by registration string. Returns the retired key, if any.
fn adopt_item(
    items: &mut Vec<TrayItem>,
    seen: &mut HashSet<String>,
    item: TrayItem,
    events: &Sender<TrayEvent>,
) -> Result<Option<String>> {
    if let Some(existing) = items.iter_mut().find(|existing| existing.key == item.key) {
        if *existing != item {
            *existing = item.clone();
            if !send(events, TrayEvent::Updated(item))? {
                return Ok(None);
            }
        }
        return Ok(None);
    }
    let replaced = items
        .iter()
        .position(|existing| existing.owner == item.owner && existing.path == item.path)
        .map(|index| items.remove(index).key);
    if let Some(old) = &replaced {
        seen.remove(old);
        if !send(events, TrayEvent::Removed(old.clone()))? {
            return Ok(replaced);
        }
    }
    seen.insert(item.key.clone());
    items.push(item.clone());
    if !send(events, TrayEvent::Added(item))? {
        return Ok(replaced);
    }
    Ok(replaced)
}

/// Drop one item by registration key and tell the parent when it was shown.
fn remove_item(
    items: &mut Vec<TrayItem>,
    seen: &mut HashSet<String>,
    key: &str,
    events: &Sender<TrayEvent>,
) -> Result<()> {
    seen.remove(key);
    let known = items.iter().any(|item| item.key == key);
    items.retain(|item| item.key != key);
    if known {
        send(events, TrayEvent::Removed(key.to_string()))?;
    }
    Ok(())
}

/// Replace one item's properties in place, keeping its registration key.
fn refresh_item(
    items: &mut Vec<TrayItem>,
    updated: TrayItem,
    events: &Sender<TrayEvent>,
) -> Result<()> {
    let Some(existing) = items.iter_mut().find(|item| item.key == updated.key) else {
        return Ok(());
    };
    if *existing == updated {
        return Ok(());
    }
    *existing = updated.clone();
    send(events, TrayEvent::Updated(updated))?;
    Ok(())
}

/// Emit the watcher's `StatusNotifierItemUnregistered` for a vanished item.
fn emit_watcher_unregistered(connection: &Connection, key: &str) -> Result<()> {
    let iface = connection
        .object_server()
        .interface::<_, WatcherServer>(WATCHER_PATH)
        .context("look up the StatusNotifierWatcher interface")?;
    zbus::block_on(WatcherServer::status_notifier_item_unregistered(
        iface.signal_emitter(),
        key.to_string(),
    ))
    .context("emit StatusNotifierItemUnregistered")?;
    Ok(())
}

/// Push one event; `false` means the calloop receiver was dropped.
fn send(events: &Sender<TrayEvent>, event: TrayEvent) -> Result<bool> {
    Ok(events.send(event).is_ok())
}

fn signal_arg<T>(message: &zbus::Message) -> Option<T>
where
    T: zbus::zvariant::Type + serde::de::DeserializeOwned,
{
    message.body().deserialize::<T>().ok()
}

fn resolve_item(connection: &Connection, entry: &str) -> Result<TrayItem> {
    let (service, path) =
        parse_registration(entry).with_context(|| format!("invalid registration {entry:?}"))?;
    let owner = name_owner(connection, &service)?;
    read_item(connection, entry, &service, &owner, &path)
}

fn read_item(
    connection: &Connection,
    key: &str,
    service: &str,
    owner: &str,
    path: &str,
) -> Result<TrayItem> {
    let properties = read_properties(connection, service, path)?;
    Ok(ItemProperties::from_map(&properties).into_item(
        key.to_string(),
        service.to_string(),
        owner.to_string(),
        path.to_string(),
    ))
}

fn read_properties(
    connection: &Connection,
    service: &str,
    path: &str,
) -> Result<HashMap<String, OwnedValue>> {
    let reply = connection
        .call_method(
            Some(service),
            path,
            Some(PROPERTIES_INTERFACE),
            "GetAll",
            &(ITEM_INTERFACE,),
        )
        .with_context(|| format!("GetAll on {service}{path}"))?;
    let properties = reply
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .with_context(|| format!("deserialize properties of {service}{path}"))?;
    Ok(properties)
}

/// Unique bus name owning `service`.
fn name_owner(connection: &Connection, service: &str) -> Result<String> {
    if service.starts_with(':') {
        return Ok(service.to_string());
    }
    let dbus = DBusProxy::new(connection).context("create org.freedesktop.DBus proxy")?;
    let name = BusName::try_from(service).with_context(|| format!("invalid bus name {service}"))?;
    let owner = dbus
        .get_name_owner(name)
        .with_context(|| format!("resolve owner of {service}"))?;
    Ok(owner.to_string())
}

fn string_property(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let value = map.get(key)?.try_clone().ok()?;
    String::try_from(value).ok()
}

/// Reads a property that apps type either as a string or as an object path.
///
/// SNI `Menu` is an object path (`o`) in the spec, but several tray apps send a
/// plain string (`s`); both name the same D-Bus object.
fn path_property(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let value = map.get(key)?.try_clone().ok()?;
    if let Ok(text) = String::try_from(value.try_clone().ok()?) {
        return Some(text);
    }
    zbus::zvariant::ObjectPath::try_from(value)
        .ok()
        .map(|path| path.to_string())
}

fn pixmap_property(map: &HashMap<String, OwnedValue>) -> Vec<(i32, i32, Vec<u8>)> {
    map.get("IconPixmap")
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| Vec::<(i32, i32, Vec<u8>)>::try_from(value).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{Str, Value};

    fn string_value(text: &str) -> OwnedValue {
        OwnedValue::from(Str::from(text))
    }

    #[test]
    fn argb_pixmap_is_converted_to_rgba() {
        let data = [
            0x80, 0x10, 0x20, 0x30, // A=0x80 R=0x10 G=0x20 B=0x30
            0xff, 0x01, 0x02, 0x03, // A=0xff R=0x01 G=0x02 B=0x03
        ];
        let icon = parse_argb_pixmap(2, 1, &data).expect("valid 2x1 pixmap");
        assert_eq!(icon.width, 2);
        assert_eq!(icon.height, 1);
        assert_eq!(icon.rgba, vec![0x10, 0x20, 0x30, 0x80, 0x01, 0x02, 0x03, 0xff]);
    }

    #[test]
    fn argb_pixmap_honours_rowstride_padding() {
        // Two 1-pixel rows, each padded to 8 bytes.
        let data = [
            0x00, 0xaa, 0x00, 0x11, 0xde, 0xad, 0xbe, 0xef, // row 0 + padding
            0x00, 0xbb, 0x00, 0x22, 0xde, 0xad, 0xbe, 0xef, // row 1 + padding
        ];
        let icon = parse_argb_pixmap(1, 2, &data).expect("padded pixmap");
        assert_eq!(icon.rgba, vec![0xaa, 0x00, 0x11, 0x00, 0xbb, 0x00, 0x22, 0x00]);
    }

    #[test]
    fn argb_pixmap_rejects_bad_dimensions_and_short_buffers() {
        assert!(parse_argb_pixmap(0, 1, &[0; 4]).is_none());
        assert!(parse_argb_pixmap(1, 0, &[0; 4]).is_none());
        assert!(parse_argb_pixmap(-1, 1, &[0; 4]).is_none());
        assert!(parse_argb_pixmap(2, 2, &[0; 8]).is_none());
    }

    #[test]
    fn registration_entries_split_service_and_path() {
        assert_eq!(
            parse_registration(":1.33"),
            Some((":1.33".to_string(), ITEM_PATH.to_string()))
        );
        assert_eq!(
            parse_registration(":1.33/StatusNotifierItem"),
            Some((":1.33".to_string(), "/StatusNotifierItem".to_string()))
        );
        assert_eq!(
            parse_registration("org.kde.StatusNotifierItem-1-1/StatusNotifierItem"),
            Some((
                "org.kde.StatusNotifierItem-1-1".to_string(),
                "/StatusNotifierItem".to_string()
            ))
        );
        assert_eq!(
            parse_registration("org.kde.StatusNotifierItem-1-1"),
            Some((
                "org.kde.StatusNotifierItem-1-1".to_string(),
                ITEM_PATH.to_string()
            ))
        );
        assert_eq!(parse_registration(":1.33/"), Some((":1.33".to_string(), ITEM_PATH.to_string())));
        assert_eq!(parse_registration("/StatusNotifierItem"), None);
        assert_eq!(parse_registration("   "), None);
    }

    #[test]
    fn item_properties_are_typed() {
        let mut map = HashMap::new();
        map.insert("Id".to_string(), string_value("arch-update"));
        map.insert("Title".to_string(), string_value("Updates"));
        map.insert("Status".to_string(), string_value("NeedsAttention"));
        map.insert("IconName".to_string(), string_value("system-software-update"));

        let properties = ItemProperties::from_map(&map);
        assert_eq!(properties.id.as_deref(), Some("arch-update"));
        assert_eq!(properties.title.as_deref(), Some("Updates"));
        assert_eq!(properties.status.as_deref(), Some("NeedsAttention"));
        assert_eq!(properties.icon_name.as_deref(), Some("system-software-update"));
        assert!(properties.icon_pixmap.is_empty());

        let item = properties.into_item(
            ":1.7".to_string(),
            ":1.7".to_string(),
            ":1.7".to_string(),
            ITEM_PATH.to_string(),
        );
        assert_eq!(item.id, "arch-update");
        assert_eq!(item.status, TrayStatus::NeedsAttention);
    }

    #[test]
    fn missing_and_wrongly_typed_properties_degrade() {
        let mut map = HashMap::new();
        map.insert("Id".to_string(), OwnedValue::from(42u32));
        map.insert("Status".to_string(), string_value("SomethingNew"));

        let properties = ItemProperties::from_map(&map);
        assert_eq!(properties.id, None);
        assert_eq!(properties.status.as_deref(), Some("SomethingNew"));

        let item = properties.into_item(
            ":1.9".to_string(),
            ":1.9".to_string(),
            ":1.9".to_string(),
            ITEM_PATH.to_string(),
        );
        assert_eq!(item.id, ":1.9", "missing Id falls back to the bus name");
        assert_eq!(item.status, TrayStatus::Unknown);
        assert_eq!(item.title, "");
    }

    #[test]
    fn pixmap_property_is_typed_from_owned_value() {
        let mut map = HashMap::new();
        let value = Value::from(vec![(1i32, 1i32, vec![0x00u8, 0xff, 0x00, 0x00])]);
        map.insert(
            "IconPixmap".to_string(),
            OwnedValue::try_from(value).expect("owned value"),
        );
        let properties = ItemProperties::from_map(&map);
        assert_eq!(properties.icon_pixmap.len(), 1);
        let item = properties.into_item(
            ":1.1".to_string(),
            ":1.1".to_string(),
            ":1.1".to_string(),
            ITEM_PATH.to_string(),
        );
        assert_eq!(
            item.icon_pixmap,
            vec![IconPixmap::new(1, 1, vec![0xff, 0x00, 0x00, 0x00]).unwrap()]
        );
    }

    #[test]
    fn menu_object_path_is_typed_from_either_signature() {
        // The spec types `Menu` as an object path (`o`).
        let mut map = HashMap::new();
        let path = zbus::zvariant::ObjectPath::from_static_str("/MenuBar").expect("path");
        map.insert(
            "Menu".to_string(),
            OwnedValue::try_from(Value::ObjectPath(path)).expect("owned value"),
        );
        assert_eq!(ItemProperties::from_map(&map).menu.as_deref(), Some("/MenuBar"));

        // Several apps send a plain string instead.
        let mut map = HashMap::new();
        map.insert("Menu".to_string(), string_value("/org/ayatana/Menu"));
        assert_eq!(
            ItemProperties::from_map(&map).menu.as_deref(),
            Some("/org/ayatana/Menu")
        );

        // No menu advertised: the item simply has none.
        assert_eq!(ItemProperties::from_map(&HashMap::new()).menu, None);
        let item = ItemProperties::default().into_item(
            ":1.4".to_string(),
            ":1.4".to_string(),
            ":1.4".to_string(),
            ITEM_PATH.to_string(),
        );
        assert_eq!(item.menu, None);
    }

    #[test]
    fn signals_are_classified() {
        assert_eq!(
            classify_signal(Some(WATCHER_INTERFACE), Some("StatusNotifierItemRegistered")),
            SignalKind::WatcherRegistered
        );
        assert_eq!(
            classify_signal(Some(WATCHER_INTERFACE), Some("StatusNotifierItemUnregistered")),
            SignalKind::WatcherUnregistered
        );
        assert_eq!(
            classify_signal(Some("org.freedesktop.DBus"), Some("NameOwnerChanged")),
            SignalKind::WatcherNameOwnerChanged
        );
        assert_eq!(
            classify_signal(Some(ITEM_INTERFACE), Some("NewIcon")),
            SignalKind::ItemChanged
        );
        assert_eq!(
            classify_signal(Some(ITEM_INTERFACE), Some("NewAttentionIcon")),
            SignalKind::ItemChanged
        );
        assert_eq!(
            classify_signal(Some(ITEM_INTERFACE), Some("Activate")),
            SignalKind::Other
        );
        assert_eq!(classify_signal(None, None), SignalKind::Other);
    }

    #[test]
    fn backoff_is_bounded_and_resets() {
        let mut backoff = Backoff::new(Duration::from_millis(250), Duration::from_secs(2));
        let delays: Vec<_> = (0..6).map(|_| backoff.next_delay()).collect();
        assert_eq!(
            delays,
            vec![
                Duration::from_millis(250),
                Duration::from_millis(500),
                Duration::from_millis(1000),
                Duration::from_millis(2000),
                Duration::from_millis(2000),
                Duration::from_millis(2000),
            ]
        );
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(250));
    }

    #[test]
    fn status_strings_are_typed() {
        assert_eq!(TrayStatus::parse("Active"), TrayStatus::Active);
        assert_eq!(TrayStatus::parse("Passive"), TrayStatus::Passive);
        assert_eq!(TrayStatus::parse("NeedsAttention"), TrayStatus::NeedsAttention);
        assert_eq!(TrayStatus::parse(""), TrayStatus::Unknown);
        assert_eq!(TrayStatus::parse("active"), TrayStatus::Unknown);
    }

    #[test]
    fn item_registration_arguments_are_normalized() {
        assert_eq!(
            parse_item_registration(":1.5", ":1.5"),
            Some((
                ":1.5".to_string(),
                ":1.5".to_string(),
                ITEM_PATH.to_string()
            ))
        );
        assert_eq!(
            parse_item_registration(
                "org.kde.StatusNotifierItem-1-1/StatusNotifierItem",
                ":1.5"
            ),
            Some((
                "org.kde.StatusNotifierItem-1-1/StatusNotifierItem".to_string(),
                "org.kde.StatusNotifierItem-1-1".to_string(),
                "/StatusNotifierItem".to_string()
            ))
        );
        assert_eq!(
            parse_item_registration("/org/ayatana/NotificationItem/foo", ":1.9"),
            Some((
                ":1.9/org/ayatana/NotificationItem/foo".to_string(),
                ":1.9".to_string(),
                "/org/ayatana/NotificationItem/foo".to_string()
            ))
        );
        assert_eq!(
            parse_item_registration("  org.example.Item  ", ":1.2"),
            Some((
                "org.example.Item".to_string(),
                "org.example.Item".to_string(),
                ITEM_PATH.to_string()
            ))
        );
        assert_eq!(
            parse_item_registration("org.example.Item/", ":1.2"),
            Some((
                "org.example.Item/".to_string(),
                "org.example.Item".to_string(),
                ITEM_PATH.to_string()
            ))
        );
        assert_eq!(parse_item_registration("", ":1.2"), None);
        assert_eq!(parse_item_registration("/StatusNotifierItem", ""), None);
    }

    #[test]
    fn watcher_state_tracks_items_hosts_and_properties() {
        let mut state = WatcherState::default();
        assert!(state.registered_items().is_empty());
        assert!(!state.is_status_notifier_host_registered());
        assert_eq!(state.protocol_version(), 0);

        assert!(state.register_item(":1.5"));
        assert!(!state.register_item(":1.5"));
        assert!(state.register_item("org.example.Item/StatusNotifierItem"));
        assert_eq!(
            state.registered_items(),
            vec![
                ":1.5".to_string(),
                "org.example.Item/StatusNotifierItem".to_string()
            ]
        );

        assert!(state.register_host(":1.5"));
        assert!(!state.register_host(":1.5"));
        assert!(state.is_status_notifier_host_registered());
        assert!(state.unregister_host(":1.5"));
        assert!(!state.unregister_host(":1.5"));
        assert!(!state.is_status_notifier_host_registered());

        assert!(state.unregister_item(":1.5"));
        assert!(!state.unregister_item(":1.5"));
        assert_eq!(
            state.registered_items(),
            vec!["org.example.Item/StatusNotifierItem".to_string()]
        );
    }

    #[test]
    fn watcher_state_prunes_vanished_bus_names() {
        let mut state = WatcherState::default();
        state.register_item(":1.5");
        state.register_item(":1.5/StatusNotifierItem");
        state.register_item("org.example.Item/StatusNotifierItem");
        state.register_host(":1.5");

        assert_eq!(
            state.remove_items_for_name(":1.5"),
            vec![":1.5".to_string(), ":1.5/StatusNotifierItem".to_string()]
        );
        assert_eq!(
            state.registered_items(),
            vec!["org.example.Item/StatusNotifierItem".to_string()]
        );
        assert!(state.remove_hosts_for_name(":1.5"));
        assert!(!state.remove_hosts_for_name(":1.5"));
        assert!(state.remove_items_for_name(":1.5").is_empty());
    }

    #[test]
    fn role_resolution_never_steals_an_owned_watcher() {
        assert_eq!(role_from_reply(RequestNameReply::PrimaryOwner), Role::Watcher);
        assert_eq!(role_from_reply(RequestNameReply::AlreadyOwner), Role::Watcher);
        assert_eq!(role_from_reply(RequestNameReply::Exists), Role::Client);
        assert_eq!(role_from_reply(RequestNameReply::InQueue), Role::Client);
    }

    // ---- private-bus coexistence tests -------------------------------------
    //
    // Every test starts its own dbus-daemon and connects by address, so the
    // user's session bus is never touched. Fake watcher and item peers stand in
    // for kded6 and tray applications.

    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{channel, Receiver, TryRecvError};
    use std::thread;
    use std::time::Instant;

    use zbus::blocking::connection::Builder as BlockingBuilder;

    struct TestBus {
        child: Child,
        address: String,
    }

    impl TestBus {
        fn start() -> Self {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("start a private dbus-daemon");
            let stdout = child.stdout.take().expect("dbus-daemon address pipe");
            let mut address = String::new();
            BufReader::new(stdout)
                .read_line(&mut address)
                .expect("read the private bus address");
            Self {
                child,
                address: address.trim().to_string(),
            }
        }

        fn connect(&self) -> Connection {
            BlockingBuilder::address(self.address.as_str())
                .expect("valid private bus address")
                .build()
                .expect("connect to the private bus")
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn wait_for(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if ready() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("condition was not met within 5s");
    }

    #[derive(Default)]
    struct FakeWatcherState {
        items: Vec<String>,
        hosts: Vec<String>,
    }

    struct FakeWatcher {
        state: Arc<Mutex<FakeWatcherState>>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl FakeWatcher {
        fn register_status_notifier_item(&self, service: &str) {
            let mut state = self.state.lock().unwrap();
            if !state.items.iter().any(|item| item == service) {
                state.items.push(service.to_string());
            }
        }

        fn register_status_notifier_host(&self, service: &str) {
            let mut state = self.state.lock().unwrap();
            if !state.hosts.iter().any(|host| host == service) {
                state.hosts.push(service.to_string());
            }
        }

        #[zbus(property, name = "RegisteredStatusNotifierItems")]
        fn registered_items(&self) -> Vec<String> {
            self.state.lock().unwrap().items.clone()
        }

        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            !self.state.lock().unwrap().hosts.is_empty()
        }

        #[zbus(property)]
        fn protocol_version(&self) -> i32 {
            0
        }
    }

    struct WatcherPeer {
        connection: Connection,
        state: Arc<Mutex<FakeWatcherState>>,
    }

    impl WatcherPeer {
        fn start(bus: &TestBus, items: Vec<String>) -> Self {
            Self::start_with(bus, items, false)
        }

        fn start_replacing(bus: &TestBus, items: Vec<String>) -> Self {
            Self::start_with(bus, items, true)
        }

        fn start_with(bus: &TestBus, items: Vec<String>, replacing: bool) -> Self {
            let connection = bus.connect();
            let state = Arc::new(Mutex::new(FakeWatcherState {
                items,
                hosts: Vec::new(),
            }));
            connection
                .object_server()
                .at(
                    WATCHER_PATH,
                    FakeWatcher {
                        state: state.clone(),
                    },
                )
                .unwrap();
            let flags = if replacing {
                RequestNameFlags::ReplaceExisting | RequestNameFlags::DoNotQueue
            } else {
                RequestNameFlags::DoNotQueue.into()
            };
            let reply = connection
                .request_name_with_flags(WATCHER_SERVICE, flags)
                .unwrap();
            assert!(matches!(
                reply,
                RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
            ));
            Self { connection, state }
        }

        fn hosts(&self) -> Vec<String> {
            self.state.lock().unwrap().hosts.clone()
        }

        fn add_item(&self, key: &str) {
            {
                let mut state = self.state.lock().unwrap();
                if !state.items.iter().any(|item| item == key) {
                    state.items.push(key.to_string());
                }
            }
            self.emit("StatusNotifierItemRegistered", key);
        }

        fn remove_item(&self, key: &str) {
            self.state.lock().unwrap().items.retain(|item| item != key);
            self.emit("StatusNotifierItemUnregistered", key);
        }

        fn emit(&self, member: &str, key: &str) {
            self.connection
                .emit_signal(
                    None::<&str>,
                    WATCHER_PATH,
                    WATCHER_INTERFACE,
                    member,
                    &(key.to_string(),),
                )
                .unwrap();
        }
    }

    #[derive(Clone)]
    struct FakeItemState {
        id: String,
        title: String,
        status: String,
        icon_name: String,
    }

    struct FakeItem {
        state: Arc<Mutex<FakeItemState>>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl FakeItem {
        #[zbus(property)]
        fn id(&self) -> String {
            self.state.lock().unwrap().id.clone()
        }

        #[zbus(property)]
        fn title(&self) -> String {
            self.state.lock().unwrap().title.clone()
        }

        #[zbus(property)]
        fn status(&self) -> String {
            self.state.lock().unwrap().status.clone()
        }

        #[zbus(property)]
        fn icon_name(&self) -> String {
            self.state.lock().unwrap().icon_name.clone()
        }
    }

    struct ItemPeer {
        connection: Connection,
        state: Arc<Mutex<FakeItemState>>,
        path: String,
    }

    impl ItemPeer {
        fn start(bus: &TestBus, service: &str) -> Self {
            let connection = bus.connect();
            let state = Arc::new(Mutex::new(FakeItemState {
                id: service.to_string(),
                title: "Test item".to_string(),
                status: "Active".to_string(),
                icon_name: "application-x-executable".to_string(),
            }));
            connection
                .object_server()
                .at(
                    ITEM_PATH,
                    FakeItem {
                        state: state.clone(),
                    },
                )
                .unwrap();
            let reply = connection
                .request_name_with_flags(service, RequestNameFlags::DoNotQueue.into())
                .unwrap();
            assert!(matches!(
                reply,
                RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
            ));
            Self {
                connection,
                state,
                path: ITEM_PATH.to_string(),
            }
        }

        fn set_title(&self, title: &str) {
            self.state.lock().unwrap().title = title.to_string();
            self.connection
                .emit_signal(
                    None::<&str>,
                    self.path.as_str(),
                    ITEM_INTERFACE,
                    "NewTitle",
                    &(),
                )
                .unwrap();
        }
    }

    struct Session {
        events: calloop::channel::Channel<TrayEvent>,
        done: Receiver<()>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
        address: String,
    }

    impl Session {
        fn start(bus: &TestBus) -> Self {
            let (tx, events) = calloop::channel::channel();
            let (done_tx, done) = channel();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = stop.clone();
            let address = bus.address.clone();
            let thread_address = address.clone();
            let handle = thread::spawn(move || {
                let mut carry = Carry::default();
                while !thread_stop.load(Ordering::Relaxed) {
                    let Ok(connection) = BlockingBuilder::address(thread_address.as_str())
                        .and_then(|builder| builder.build())
                    else {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let _ = observe_connection(&connection, &tx, &mut carry, &thread_stop);
                    thread::sleep(Duration::from_millis(5));
                }
                let _ = done_tx.send(());
            });
            Self {
                events,
                done,
                stop,
                handle: Some(handle),
                address,
            }
        }

        fn next(&self) -> TrayEvent {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match self.events.try_recv() {
                    Ok(event) => return event,
                    Err(TryRecvError::Empty) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(TryRecvError::Empty) => panic!("no tray event within 5s"),
                    Err(TryRecvError::Disconnected) => panic!("tray event channel closed"),
                }
            }
        }

        fn next_started(&self) -> Vec<TrayItem> {
            loop {
                if let TrayEvent::Started(items) = self.next() {
                    return items;
                }
            }
        }

        fn next_added(&self) -> TrayItem {
            loop {
                if let TrayEvent::Added(item) = self.next() {
                    return item;
                }
            }
        }

        fn stop(mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Ok(connection) = BlockingBuilder::address(self.address.as_str())
                .and_then(|builder| builder.build())
            {
                let _ = connection.emit_signal(
                    None::<&str>,
                    "/",
                    "org.freedesktop.DBus",
                    "Wakeup",
                    &(),
                );
            }
            let _ = self.done.recv_timeout(Duration::from_secs(5));
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
        }
    }

    #[test]
    fn host_role_reads_the_standard_property_and_follows_an_external_watcher() {
        let bus = TestBus::start();
        let item = ItemPeer::start(&bus, "org.example.Item");
        let watcher = WatcherPeer::start(&bus, vec!["org.example.Item".to_string()]);
        let session = Session::start(&bus);

        let started = session.next_started();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].key, "org.example.Item");
        assert_eq!(started[0].title, "Test item");
        assert!(
            watcher
                .hosts()
                .iter()
                .any(|host| host.starts_with(HOST_SERVICE_PREFIX)),
            "host registered under its conventional name: {:?}",
            watcher.hosts()
        );

        let _second = ItemPeer::start(&bus, "org.example.Item2");
        watcher.add_item("org.example.Item2");
        let added = session.next_added();
        assert_eq!(added.key, "org.example.Item2");

        item.set_title("Updated title");
        match session.next() {
            TrayEvent::Updated(updated) => {
                assert_eq!(updated.key, "org.example.Item");
                assert_eq!(updated.title, "Updated title");
            }
            other => panic!("expected Updated, got {other:?}"),
        }

        watcher.remove_item("org.example.Item2");
        match session.next() {
            TrayEvent::Removed(key) => assert_eq!(key, "org.example.Item2"),
            other => panic!("expected Removed, got {other:?}"),
        }
        session.stop();
    }

    #[test]
    fn host_takes_over_when_the_external_watcher_leaves_and_keeps_its_items() {
        let bus = TestBus::start();
        let _item = ItemPeer::start(&bus, "org.example.Item");
        let watcher = WatcherPeer::start(&bus, vec!["org.example.Item".to_string()]);
        let session = Session::start(&bus);
        assert_eq!(session.next_started().len(), 1);

        drop(watcher);
        let probe = bus.connect();
        wait_for(|| {
            read_string_array_property(
                &probe,
                WATCHER_SERVICE,
                WATCHER_PATH,
                WATCHER_INTERFACE,
                "RegisteredStatusNotifierItems",
            )
            .map(|items| items == vec!["org.example.Item".to_string()])
            .unwrap_or(false)
        });

        let reply = probe
            .call_method(
                Some(WATCHER_SERVICE),
                WATCHER_PATH,
                Some(PROPERTIES_INTERFACE),
                "Get",
                &(WATCHER_INTERFACE, "IsStatusNotifierHostRegistered"),
            )
            .unwrap();
        let value = reply.body().deserialize::<OwnedValue>().unwrap();
        assert!(bool::try_from(value).unwrap(), "we host our own watcher");

        let _second = ItemPeer::start(&bus, "org.example.Item2");
        probe
            .call_method(
                Some(WATCHER_SERVICE),
                WATCHER_PATH,
                Some(WATCHER_INTERFACE),
                "RegisterStatusNotifierItem",
                &("org.example.Item2",),
            )
            .unwrap();
        assert_eq!(session.next_added().key, "org.example.Item2");
        session.stop();
    }

    /// The LIVE Cachy-Update applet's DBusMenu (F17 T11 S14, re-introspected
    /// read-only over the session bus during S14's retest: busctl call
    /// … GetLayout 0 3 0, the reply's verbatim ids and labels). The root
    /// carries `children-display: submenu` and VISIBLE children — a header
    /// row and a packages submenu with nested rows — while updates are
    /// pending. (At T11's introspection the same menu answered zero
    /// children: the layout is dynamic, the shell must answer both
    /// shapes.) Children ride the `av` (array-of-variant) wire type, the
    /// nested submenu's children included. The node rides the same wire
    /// type the client deserializes (`menu.rs` `RawNode`).
    type LayoutNode = (i32, std::collections::HashMap<String, OwnedValue>, Vec<OwnedValue>);

    /// One layout node exactly as a child variant off the bus:
    /// `(id, properties, children)` with `av` children. Built as owned
    /// values, then handed to the wire type at the boundary.
    fn layout_node(id: i32, properties: Vec<(&str, &str)>, children: Vec<Value<'static>>) -> Value<'static> {
        let mut map = std::collections::HashMap::new();
        for (key, value) in properties {
            map.insert(key.to_string(), value.to_string());
        }
        Value::from((id, map, children))
    }

    struct RealShapeMenu;

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl RealShapeMenu {
        fn get_layout(
            &self,
            _parent: i32,
            _recursion_depth: i32,
            _property_names: Vec<String>,
        ) -> (u32, LayoutNode) {
            let mut root: std::collections::HashMap<String, OwnedValue> =
                std::collections::HashMap::new();
            root.insert("children-display".to_string(), string_value("submenu"));
            let packages = layout_node(
                270,
                vec![("children-display", "submenu"), ("label", "Todo (65)")],
                vec![
                    layout_node(271, vec![("label", "amd-ucode 1:20261124-1 -> 1:20261224-3")], vec![]),
                    layout_node(272, vec![("label", "archlinux-appstream-data 20261017-1 -> 20261227-1")], vec![]),
                    layout_node(273, vec![("label", "archlinux-contrib 20261025-2 -> 20261227-1")], vec![]),
                ],
            );
            let header =
                layout_node(269, vec![("label", "65 actualizaciones disponibles")], vec![]);
            (
                2,
                (
                    0,
                    root,
                    vec![OwnedValue::try_from(header).expect("owned header node"), OwnedValue::try_from(packages).expect("owned submenu node")],
                ),
            )
        }

        fn about_to_show(&self, _id: i32) -> bool {
            false
        }
    }

    /// The LIVE Cachy-Update applet's SNI item, verbatim: `ItemIsMenu`
    /// is false yet `Menu=/MenuBar` is still exported — the shape that
    /// routes the hover to a menu fetch that can never fill a box.
    struct RealShapeItem;

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl RealShapeItem {
        #[zbus(property)]
        fn id(&self) -> String {
            "Cachy-Update".to_string()
        }

        #[zbus(property)]
        fn title(&self) -> String {
            "Cachy-Update".to_string()
        }

        #[zbus(property)]
        fn status(&self) -> String {
            "Active".to_string()
        }

        #[zbus(property)]
        fn icon_name(&self) -> String {
            "cachy-update_updates-available-blue".to_string()
        }

        #[zbus(property)]
        fn item_is_menu(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn menu(&self) -> zbus::zvariant::ObjectPath<'static> {
            "/MenuBar".try_into().expect("static path")
        }
    }

    impl RealShapeItem {
        fn start(bus: &TestBus, service: &str) -> Connection {
            let connection = bus.connect();
            connection.object_server().at(ITEM_PATH, RealShapeItem).unwrap();
            connection.object_server().at("/MenuBar", RealShapeMenu).unwrap();
            let reply = connection
                .request_name_with_flags(service, RequestNameFlags::DoNotQueue.into())
                .unwrap();
            assert!(matches!(
                reply,
                RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
            ));
            connection
        }
    }

    #[test]
    fn the_live_updater_item_exports_a_menu_with_visible_rows() {
        // The REAL item's shape over a private bus: the watcher resolves
        // Menu=Some("/MenuBar") (so the hover routes the menu, never the
        // tip), and the menu answers the measured reply — visible rows at
        // the root, the packages submenu nested below (S14 retest; at T11
        // the same menu answered an empty layout, so the shell must
        // answer both shapes).
        let bus = TestBus::start();
        let connection = RealShapeItem::start(&bus, "org.kde.StatusNotifierItem-2020-1");
        let _watcher = WatcherPeer::start(&bus, vec!["org.kde.StatusNotifierItem-2020-1".to_string()]);
        let session = Session::start(&bus);
        let items = session.next_started();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.id, "Cachy-Update");
        assert_eq!(item.title, "Cachy-Update");
        assert_eq!(
            item.menu.as_deref(),
            Some("/MenuBar"),
            "the Menu property reaches the shell despite ItemIsMenu=false"
        );
        // The menu answers read-only exactly like the live one.
        let client = crate::menu::MenuClient::new(&connection, item.service.clone(), "/MenuBar");
        let tree = client.fetch_layout().expect("the real shape always parses");
        let rows = crate::render::popout::menu_rows(&tree, &[]);
        assert_eq!(rows.len(), 2, "header row and packages submenu at the root");
        assert_eq!(rows[0].label, "65 actualizaciones disponibles");
        assert!(rows[1].submenu, "Todo (65) opens its nested level");
        let nested = crate::render::popout::menu_rows(&tree, &[270]);
        assert_eq!(nested.len(), 3, "the nested package rows arrive inline");
        session.stop();
    }

    /// S14: the REAL reply shape drove hover 1 to a real adoption — and
    /// every later hover to an EMPTY box (live.log: `menu fetch …
    /// wanted=false`, then every draw `ready=true … content=false`). The
    /// close-time clear must leave no identity behind, so the next hover
    /// routes a fresh fetch and paints rows again; and a stored page is
    /// paintable rows or nothing.
    #[test]
    fn every_hover_after_the_close_paints_the_menu_again() {
        let bus = TestBus::start();
        let connection = RealShapeItem::start(&bus, "org.kde.StatusNotifierItem-2020-1");
        let _watcher =
            WatcherPeer::start(&bus, vec!["org.kde.StatusNotifierItem-2020-1".to_string()]);
        // The worker's fetch, replayed read-only against the real shape.
        let client =
            crate::menu::MenuClient::new(&connection, "org.kde.StatusNotifierItem-2020-1", "/MenuBar");
        let tree = client.fetch_layout().expect("the real shape always parses");

        let key = "org.kde.StatusNotifierItem-2020-1/StatusNotifierItem".to_string();
        let service = "org.kde.StatusNotifierItem-2020-1";
        let path = "/MenuBar";
        let mut drawers = crate::desktop::drawer::DrawerState::new(crate::desktop::MotionConfig {
            open_ms: 420,
            close_ms: 240,
            leave_ms: 220,
        });
        let mut store = crate::desktop::window::TrayMenuStore::default();

        // HOVER 1: the rail routes Open, the fetch lands, the popout
        // adopts and opens over the rows (the live log's first hover).
        assert!(drawers.focus_popout(
            crate::desktop::popout::Popout::TrayMenu { key: key.clone() },
            540.0,
            Duration::from_millis(0),
        ));
        assert_eq!(
            store.adopt(true, &key, (service, path), tree.clone()),
            crate::desktop::window::TrayMenuAdoption::Adopted,
        );
        drawers.set_popout_ready(true, Duration::from_millis(0));

        // LEAVE: the grace closes the box; the drawer drive then stops
        // the watch and clears the store (the wiring's single choke
        // point, `sync_popout_menu_state`).
        drawers.close_popout(Duration::from_millis(1000));
        assert!(!drawers.popout().wants_content(), "the close retires the watch");
        store.clear();

        // HOVER 2, same identity: the store must be CLEAN — the wiring
        // routes a fresh fetch (no stored identity to trust), the fresh
        // answer re-adopts, and the page paints rows again. The
        // regression this pins: a clear that dropped the tree but kept
        // the KEY let `is_stored` lie, no fetch was routed, and the
        // popout opened an empty box.
        assert!(drawers.focus_popout(
            crate::desktop::popout::Popout::TrayMenu { key: key.clone() },
            540.0,
            Duration::from_millis(2000),
        ));
        assert!(
            !store.is_stored(&key, service, path),
            "a cleared store must route a fresh fetch on the next hover"
        );
        assert_eq!(
            store.adopt(true, &key, (service, path), tree),
            crate::desktop::window::TrayMenuAdoption::Adopted,
        );
        drawers.set_popout_ready(true, Duration::from_millis(2000));
        let page = store
            .page(&key)
            .expect("the second hover paints the menu again, never an empty box");
        let crate::render::popout::Content::Menu { tree: page_tree, path: page_path } = page
        else {
            panic!("expected a tray-menu page, got {page:?}");
        };
        assert!(
            crate::render::popout::menu_rows(&page_tree, &page_path).len() >= 2,
            "visible rows on the second hover"
        );
    }

    /// S14, the paintability gate at the store: a refused (empty) layout
    /// is never a stored page, and a stored page answers rows or `None`
    /// — the popout's readiness rides this, so the box can never paint
    /// an empty rectangle.
    #[test]
    fn the_stored_page_paints_only_visible_rows() {
        let mut store = crate::desktop::window::TrayMenuStore::default();
        // The T11 shape: a root-only layout is refused outright.
        assert_eq!(
            store.adopt(true, "key", (":1.35", "/MenuBar"), crate::menu::MenuTree::default()),
            crate::desktop::window::TrayMenuAdoption::Empty,
            "a layout with zero visible rows is refused, never stored"
        );
        assert!(store.page("key").is_none(), "no page from a refused layout");

        // A stored page answers its rows...
        let mut tree = crate::menu::MenuTree::default();
        tree.children.push(crate::menu::MenuTree {
            id: 269,
            label: "65 actualizaciones disponibles".to_string(),
            ..crate::menu::MenuTree::default()
        });
        store = crate::desktop::window::TrayMenuStore::default();
        assert_eq!(
            store.adopt(true, "key", (":1.35", "/MenuBar"), tree.clone()),
            crate::desktop::window::TrayMenuAdoption::Adopted,
        );
        assert!(store.page("key").is_some(), "rows paint");
        // ...another identity answers nothing (a switched popout never
        // renders the previous item's menu)...
        assert!(store.page("other").is_none());
        // ...and a cleared store answers nothing (the close's rule).
        store.clear();
        assert!(store.page("key").is_none(), "a cleared store paints nothing");
    }

    #[test]
    fn watcher_hands_off_to_a_replacement_without_duplicate_icons() {
        let bus = TestBus::start();
        let session = Session::start(&bus);
        assert!(session.next_started().is_empty());

        let _item = ItemPeer::start(&bus, "org.example.Item");
        let probe = bus.connect();
        probe
            .call_method(
                Some(WATCHER_SERVICE),
                WATCHER_PATH,
                Some(WATCHER_INTERFACE),
                "RegisterStatusNotifierItem",
                &("org.example.Item",),
            )
            .unwrap();
        assert_eq!(session.next_added().key, "org.example.Item");

        let watcher = WatcherPeer::start_replacing(&bus, Vec::new());
        wait_for(|| !watcher.hosts().is_empty());
        let carried = session.next_started();
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0].key, "org.example.Item");

        // Same item, new registration string: retire the old key, never show two.
        watcher.add_item("org.example.Item/StatusNotifierItem");
        match session.next() {
            TrayEvent::Removed(key) => assert_eq!(key, "org.example.Item"),
            other => panic!("expected Removed, got {other:?}"),
        }
        match session.next() {
            TrayEvent::Added(item) => {
                assert_eq!(item.key, "org.example.Item/StatusNotifierItem")
            }
            other => panic!("expected Added, got {other:?}"),
        }
        session.stop();
    }
}
