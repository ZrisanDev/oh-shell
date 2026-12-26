//! SNI system-tray client (F2 T1, specs S2/S3).
//!
//! [`watch`] is a blocking loop meant to run in its own `std::thread`, mirroring
//! the niri event-stream pattern in `main`: D-Bus events are pushed as typed
//! [`TrayEvent`]s into the calloop channel, never polled.
//!
//! The client is a StatusNotifierHost: it registers with
//! `org.kde.StatusNotifierWatcher`, snapshots `RegisteredItems`, then follows
//! the watcher's Registered/Unregistered signals and each item's `New*`
//! signals. Watcher death or a bus error reconnects with bounded exponential
//! backoff.
//!
//! No tokio runtime is involved: zbus is built with its `async-io` runtime and
//! this module only uses the blocking API.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result};
use calloop::channel::Sender;
use zbus::blocking::{Connection, MessageIterator};
use zbus::blocking::fdo::DBusProxy;
use zbus::message::Type;
use zbus::names::BusName;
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
}

/// Raw, typed view of the SNI properties we consume.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemProperties {
    pub id: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub icon_name: Option<String>,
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

    // A single broad signal rule keeps this loop single-threaded: D-Bus match
    // rules cannot OR the watcher interface with the item interface, so we
    // filter in userspace by interface/member/path/owner.
    let rule = MatchRule::builder().msg_type(Type::Signal).build();
    let mut signals = MessageIterator::for_match_rule(rule, &connection, Some(256))
        .context("subscribe to session-bus signals")?;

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
                seen.remove(&entry);
                items.retain(|item| item.key != entry);
                if !send(events, TrayEvent::Removed(entry))? {
                    return Ok(End::Closed);
                }
            }
            SignalKind::WatcherNameOwnerChanged => {
                let Some((name, _old, new_owner)) =
                    signal_arg::<(String, String, String)>(&message)
                else {
                    continue;
                };
                if name == WATCHER_SERVICE
                    && (new_owner.is_empty() || new_owner != watcher_owner)
                {
                    return Ok(End::Reconnect);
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
}
