//! SNI system-tray integration (F2 T1/T4b, specs S2/S3).
//!
//! [`watch`] is a blocking loop meant to run in its own `std::thread`, mirroring
//! the niri event-stream pattern in `main`: D-Bus events are pushed as typed
//! [`TrayEvent`]s into the calloop channel, never polled.
//!
//! Each connection resolves its role first. If `org.kde.StatusNotifierWatcher`
//! is unowned, this process claims it (never stealing an existing owner),
//! serves the watcher interface, and acts as its own host. Otherwise it is a
//! plain StatusNotifierHost registered with the existing watcher. Both roles
//! feed the same [`TrayEvent`] stream: the host loop snapshots `RegisteredItems`,
//! follows the watcher's Registered/Unregistered signals and each item's `New*`
//! signals. Watcher death or a bus error reconnects with bounded exponential
//! backoff, re-resolving the role every time.
//!
//! Bounded coverage: item disappearance is detected from the bus-visible
//! `NameOwnerChanged` for either the item's well-known name or its unique owner
//! (the watcher-visible equivalent of `NameLost`). Ownership hand-offs are not
//! re-resolved, and tooltips and SVG icons remain out of v1 scope. Each item
//! also exposes its SNI `Menu` object path, which `menu.rs` turns into the
//! right-click context menu.
//!
//! No tokio runtime is involved: zbus is built with its `async-io` runtime and
//! this module only uses the blocking API.

use std::collections::{HashMap, HashSet};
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

/// Subset of `org.kde.StatusNotifierWatcher` used by the host.
#[zbus::proxy(
    interface = "org.kde.StatusNotifierWatcher",
    default_service = "org.kde.StatusNotifierWatcher",
    default_path = "/StatusNotifierWatcher"
)]
trait StatusNotifierWatcher {
    fn register_status_notifier_host(&self, service: &str) -> zbus::Result<()>;

    #[zbus(property)]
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
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = emitter
            .connection()
            .unique_name()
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

    #[zbus(property)]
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
fn resolve_role(connection: &Connection) -> Result<Role> {
    let reply = connection
        .request_name_with_flags(WATCHER_SERVICE, RequestNameFlags::DoNotQueue.into())
        .context("request StatusNotifierWatcher name")?;
    Ok(role_from_reply(reply))
}

/// Why a connected session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Watcher or bus went away; reconnect with backoff.
    Reconnect,
    /// The parent's channel is closed; the worker can exit.
    Closed,
}

/// Blocking tray loop: connect, emit a snapshot, forward live events, and
/// reconnect on watcher death or bus errors until the event receiver is gone.
///
/// Meant to be spawned in a `std::thread` by the parent.
pub fn watch(events: Sender<TrayEvent>) -> Result<()> {
    let mut backoff = Backoff::default();
    loop {
        match watch_once(&events, &mut backoff) {
            Ok(End::Closed) => return Ok(()),
            Ok(End::Reconnect) => {}
            Err(err) => eprintln!("oh-shell tray: {err:#}"),
        }
        let delay = backoff.next_delay();
        eprintln!("oh-shell tray: reconnecting in {delay:?}");
        std::thread::sleep(delay);
    }
}

fn watch_once(events: &Sender<TrayEvent>, backoff: &mut Backoff) -> Result<End> {
    let connection = Connection::session().context("connect to the session bus")?;

    // Claim the watcher name only when it is free. If another process owns it,
    // we stay a plain host client and register with that watcher instead.
    let role = resolve_role(&connection)?;
    let watcher_state = match role {
        Role::Watcher => {
            let state = Arc::new(Mutex::new(WatcherState::default()));
            let _ = connection
                .object_server()
                .at(WATCHER_PATH, WatcherServer::new(state.clone()))
                .context("serve org.kde.StatusNotifierWatcher")?;
            Some(state)
        }
        Role::Client => None,
    };

    let watcher = StatusNotifierWatcherProxyBlocking::new(&connection)
        .context("create StatusNotifierWatcher proxy")?;
    let host = connection
        .unique_name()
        .context("session bus connection has no unique name")?
        .to_string();
    watcher
        .register_status_notifier_host(&host)
        .context("register StatusNotifierHost with the watcher")?;
    backoff.reset();

    let watcher_owner = name_owner(&connection, WATCHER_SERVICE).unwrap_or_default();

    // A single broad signal rule keeps this loop single-threaded: D-Bus match
    // rules cannot OR the watcher interface with the item interface, so we
    // filter in userspace by interface/member/path/owner. Install it before the
    // snapshot so registrations racing the snapshot are queued, not lost.
    let rule = MatchRule::builder().msg_type(Type::Signal).build();
    let mut signals = MessageIterator::for_match_rule(rule, &connection, Some(256))
        .context("subscribe to session-bus signals")?;

    let mut items = Vec::new();
    let mut seen = HashSet::new();
    match watcher.registered_items() {
        Ok(registered) => {
            for entry in registered {
                if !seen.insert(entry.clone()) {
                    continue;
                }
                match resolve_item(&connection, &entry) {
                    Ok(item) => items.push(item),
                    Err(err) => eprintln!("oh-shell tray: cannot resolve {entry}: {err:#}"),
                }
            }
        }
        Err(err) => eprintln!("oh-shell tray: cannot read RegisteredItems: {err:#}"),
    }
    if !send(events, TrayEvent::Started(items.clone()))? {
        return Ok(End::Closed);
    }

    while let Some(message) = signals.next() {
        let message = message.context("read session-bus signal")?;
        let header = message.header();
        let interface = header.interface().map(|name| name.as_str());
        let member = header.member().map(|name| name.as_str());

        match classify_signal(interface, member) {
            SignalKind::WatcherRegistered => {
                let Some(entry) = signal_arg::<String>(&message) else {
                    continue;
                };
                if !seen.insert(entry.clone()) {
                    continue;
                }
                match resolve_item(&connection, &entry) {
                    Ok(item) => {
                        items.push(item.clone());
                        if !send(events, TrayEvent::Added(item))? {
                            return Ok(End::Closed);
                        }
                    }
                    Err(err) => eprintln!("oh-shell tray: cannot resolve {entry}: {err:#}"),
                }
            }
            SignalKind::WatcherUnregistered => {
                let Some(entry) = signal_arg::<String>(&message) else {
                    continue;
                };
                let known = items.iter().any(|item| item.key == entry);
                seen.remove(&entry);
                items.retain(|item| item.key != entry);
                if known && !send(events, TrayEvent::Removed(entry))? {
                    return Ok(End::Closed);
                }
            }
            SignalKind::WatcherNameOwnerChanged => {
                let Some((name, _old, new_owner)) =
                    signal_arg::<(String, String, String)>(&message)
                else {
                    continue;
                };
                if name == WATCHER_SERVICE {
                    if new_owner.is_empty() || new_owner != watcher_owner {
                        return Ok(End::Reconnect);
                    }
                    continue;
                }
                // A non-empty new owner is a hand-off, not a disappearance.
                if !new_owner.is_empty() {
                    continue;
                }
                // Best effort: the item's well-known name or its unique owner
                // vanished. Remove every item matching either identity.
                let vanished: Vec<String> = items
                    .iter()
                    .filter(|item| item.service == name || item.owner == name)
                    .map(|item| item.key.clone())
                    .collect();
                for key in vanished {
                    seen.remove(&key);
                    items.retain(|item| item.key != key);
                    if !send(events, TrayEvent::Removed(key))? {
                        return Ok(End::Closed);
                    }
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
                        if let Err(err) = emit_watcher_unregistered(&connection, &key) {
                            eprintln!(
                                "oh-shell tray: cannot emit StatusNotifierItemUnregistered for {key}: {err:#}"
                            );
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
                let Some(index) = items
                    .iter()
                    .position(|item| item.owner == owner && item.path == path)
                else {
                    continue;
                };
                let current = &items[index];
                match read_item(
                    &connection,
                    &current.key,
                    &current.service,
                    owner,
                    path,
                ) {
                    Ok(updated) => {
                        items[index] = updated.clone();
                        if !send(events, TrayEvent::Updated(updated))? {
                            return Ok(End::Closed);
                        }
                    }
                    Err(err) => eprintln!(
                        "oh-shell tray: cannot refresh {}: {err:#}",
                        current.key
                    ),
                }
            }
            SignalKind::Other => {}
        }
    }

    Ok(End::Reconnect)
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
}
