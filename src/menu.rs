//! DBusMenu client for tray context menus (F3 T2, spec S3).
//!
//! [`MenuClient`] is a blocking zbus client for one `com.canonical.dbusmenu`
//! object. The SNI item's `Menu` property supplies the service name and the
//! object path (round 2 passes both in). [`watch`] is the matching event loop,
//! meant to run in its own `std::thread` like the tray watcher: menu signals are
//! pushed as typed [`MenuEvent`]s into the calloop channel, never polled.
//!
//! No tokio runtime is involved: zbus is built with its `async-io` runtime and
//! this module only uses the blocking API.
//!
//! Bounded coverage (S3 v1): labels, enabled state, submenu detection and
//! nested children are modelled. Item icons, checkbox/radio state, separators
//! and keyboard navigation are out of scope.

use std::collections::HashMap;

use anyhow::{Context, Result};
use calloop::channel::Sender;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::{Dict, DynamicType, OwnedValue, Structure, Value};
use zbus::MatchRule;

/// Interface implemented by a tray item's context menu.
pub const MENU_INTERFACE: &str = "com.canonical.dbusmenu";
/// Id of the root node of every DBusMenu layout.
pub const ROOT_ID: u32 = 0;

/// `recursion_depth` value that asks for the whole tree.
const FULL_RECURSION: i32 = -1;
/// Hard cap on nested submenus kept in a [`MenuTree`].
///
/// Menu apps are untrusted: a cyclic or absurdly deep layout must not overflow
/// the stack. S3 only needs one nesting level; the cap leaves plenty of slack.
const MAX_DEPTH: usize = 16;

/// One layout node as it appears on the wire: `(id, properties, children)`.
///
/// DBusMenu ids are `int32` on the wire (`(ia{sv}av)`); [`MenuTree`] stores the
/// non-negative values as `u32`.
type RawNode = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

/// One entry of a tray item's context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuTree {
    /// DBusMenu item id, used by [`MenuClient::click`].
    pub id: u32,
    /// Human-readable label with mnemonics already stripped.
    ///
    /// DBusMenu labels use `_` as a mnemonic marker (`_Open` → `Open`) and
    /// `__` for a literal underscore (`Save __as` → `Save _as`). The renderer
    /// gets plain text and never has to unescape it.
    pub label: String,
    /// Whether the item can be activated. DBusMenu defaults to `true`.
    pub enabled: bool,
    /// The `children-display` property equals `"submenu"`.
    pub submenu: bool,
    /// Nested items, at most [`MAX_DEPTH`] levels deep.
    pub children: Vec<MenuTree>,
}

impl Default for MenuTree {
    fn default() -> Self {
        Self {
            id: ROOT_ID,
            label: String::new(),
            enabled: true,
            submenu: false,
            children: Vec::new(),
        }
    }
}

impl MenuTree {
    /// Whether activating this item should open a submenu.
    ///
    /// Either the app advertised `children-display: submenu` (the children may
    /// be fetched lazily) or children are already present.
    pub fn opens_submenu(&self) -> bool {
        self.submenu || !self.children.is_empty()
    }

    /// Find the item with `id` anywhere in the tree.
    pub fn find(&self, id: u32) -> Option<&MenuTree> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(id))
    }
}

/// Typed events pushed to the parent's calloop channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEvent {
    /// The layout changed; carries the freshly fetched tree so the UI thread
    /// never has to do a blocking D-Bus call.
    Updated(MenuTree),
    /// The menu app asked to activate this item (`ItemActivationRequested`,
    /// e.g. from accessibility or keyboard input).
    Clicked(u32),
}

/// Blocking client for one tray item's `com.canonical.dbusmenu` object.
#[derive(Clone)]
pub struct MenuClient {
    connection: Connection,
    service: String,
    path: String,
}

impl MenuClient {
    /// Build a client from an existing connection plus the tray item's `Menu`
    /// property values (service name and object path).
    pub fn new(
        connection: &Connection,
        service: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            connection: connection.clone(),
            service: service.into(),
            path: path.into(),
        }
    }

    /// Fetch and parse the whole menu layout (`GetLayout` on the root).
    ///
    /// The revision is not exposed: v1 refreshes by re-fetching, not by
    /// reconciling revisions.
    pub fn fetch_layout(&self) -> Result<MenuTree> {
        let reply = self.call(
            "GetLayout",
            &(ROOT_ID as i32, FULL_RECURSION, Vec::<String>::new()),
        )?;
        let (_, layout) = reply
            .body()
            .deserialize::<(u32, RawNode)>()
            .with_context(|| {
                format!(
                    "deserialize GetLayout reply from {}{}",
                    self.service, self.path
                )
            })?;
        Ok(parse_layout(&layout))
    }

    /// Tell the app the menu is about to be shown (`AboutToShow`).
    ///
    /// Returns the app's `needUpdate` flag: `true` means it will emit
    /// `LayoutUpdated`, which [`watch`] turns into a fresh [`MenuEvent::Updated`].
    pub fn about_to_show(&self, id: u32) -> Result<bool> {
        let reply = self.call("AboutToShow", &(wire_id(id)?,))?;
        reply
            .body()
            .deserialize::<bool>()
            .context("deserialize AboutToShow reply")
    }

    /// Send a `clicked` event for item `id` (`Event`).
    ///
    /// The caller closes the popup afterwards; the app performs the action.
    pub fn click(&self, id: u32) -> Result<()> {
        let (id, event_id, data, timestamp) = event_args(wire_id(id)?);
        self.call("Event", &(id, event_id, data, timestamp))?;
        Ok(())
    }

    /// One method call on this menu object.
    fn call<B>(&self, method: &str, body: &B) -> Result<zbus::Message>
    where
        B: serde::ser::Serialize + DynamicType,
    {
        self.connection
            .call_method(
                Some(self.service.as_str()),
                self.path.as_str(),
                Some(MENU_INTERFACE),
                method,
                body,
            )
            .with_context(|| format!("{method} on {}{}", self.service, self.path))
    }
}

/// DBusMenu item ids are `int32` on the wire; [`MenuTree`] stores `u32`.
fn wire_id(id: u32) -> Result<i32> {
    i32::try_from(id).context("DBusMenu item id does not fit in int32")
}

/// Arguments of `com.canonical.dbusmenu.Event` for a click.
///
/// `data` is an `int32` payload (0: no button information) and the timestamp is
/// 0 because the popup does not forward an input event time.
fn event_args(id: i32) -> (i32, &'static str, Value<'static>, u32) {
    (id, "clicked", Value::from(0i32), 0)
}

/// What one `com.canonical.dbusmenu` signal means for us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuSignalKind {
    /// The layout or an item's properties changed: re-fetch.
    Updated,
    /// The app requested activation of an item.
    ActivationRequested,
    /// Anything else on the interface.
    Other,
}

/// Classify a signal by member name.
pub fn classify_signal(member: Option<&str>) -> MenuSignalKind {
    match member {
        Some("LayoutUpdated") | Some("ItemsPropertiesUpdated") => MenuSignalKind::Updated,
        Some("ItemActivationRequested") => MenuSignalKind::ActivationRequested,
        _ => MenuSignalKind::Other,
    }
}

/// Follow one menu's signals until the bus connection or the channel ends.
///
/// Meant to be spawned in a `std::thread` by the parent. The match rule is
/// installed before the initial fetch, so an update racing the snapshot is
/// queued instead of lost (same ordering as the tray watcher). Layout refreshes
/// are fetched here, on the worker thread, and pushed to the UI thread.
pub fn watch(client: MenuClient, events: Sender<MenuEvent>) -> Result<()> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(client.service.as_str())
        .context("invalid DBusMenu service name")?
        .interface(MENU_INTERFACE)
        .context("invalid DBusMenu interface")?
        .path(client.path.as_str())
        .context("invalid DBusMenu object path")?
        .build();
    let mut signals = MessageIterator::for_match_rule(rule, &client.connection, Some(64))
        .context("subscribe to DBusMenu signals")?;

    // The rule is installed first: tell the app the menu is about to show,
    // then fetch. Many menus only fill their rows here (the layout is empty
    // otherwise), and a `needUpdate` answer arrives as LayoutUpdated, which
    // this loop turns into a refetch.
    if let Err(err) = client.about_to_show(ROOT_ID) {
        eprintln!("oh-shell menu: AboutToShow failed: {err:#}");
    }

    match client.fetch_layout() {
        Ok(tree) => {
            if events.send(MenuEvent::Updated(tree)).is_err() {
                return Ok(());
            }
        }
        Err(err) => eprintln!("oh-shell menu: cannot read layout: {err:#}"),
    }

    while let Some(message) = signals.next() {
        let message = message.context("read session-bus signal")?;
        let header = message.header();
        if header.interface().map(|name| name.as_str()) != Some(MENU_INTERFACE) {
            continue;
        }
        if header.path().map(|path| path.as_str()) != Some(client.path.as_str()) {
            continue;
        }
        match classify_signal(header.member().map(|member| member.as_str())) {
            MenuSignalKind::Updated => match client.fetch_layout() {
                Ok(tree) => {
                    if events.send(MenuEvent::Updated(tree)).is_err() {
                        return Ok(());
                    }
                }
                Err(err) => eprintln!("oh-shell menu: cannot refresh layout: {err:#}"),
            },
            MenuSignalKind::ActivationRequested => {
                let Some((id, _timestamp)) = signal_arg::<(i32, u32)>(&message) else {
                    continue;
                };
                let id = u32::try_from(id).unwrap_or_default();
                if events.send(MenuEvent::Clicked(id)).is_err() {
                    return Ok(());
                }
            }
            MenuSignalKind::Other => {}
        }
    }

    Ok(())
}

fn signal_arg<T>(message: &zbus::Message) -> Option<T>
where
    T: zbus::zvariant::Type + serde::de::DeserializeOwned,
{
    message.body().deserialize::<T>().ok()
}

/// Parse the root layout node into the public tree.
fn parse_layout(node: &RawNode) -> MenuTree {
    parse_node(node, 0).unwrap_or_default()
}

/// Convert one wire node (and, below the depth cap, its children).
///
/// Nodes with a negative id are protocol violations and are dropped.
fn parse_node(node: &RawNode, depth: usize) -> Option<MenuTree> {
    let (raw_id, properties, raw_children) = node;
    let mut tree = MenuTree {
        id: u32::try_from(*raw_id).ok()?,
        label: string_property(properties, "label")
            .map(|label| strip_mnemonics(&label))
            .unwrap_or_default(),
        enabled: bool_property(properties, "enabled").unwrap_or(true),
        submenu: string_property(properties, "children-display").as_deref() == Some("submenu"),
        children: Vec::new(),
    };
    if depth < MAX_DEPTH {
        tree.children = raw_children
            .iter()
            .filter_map(|child| {
                let structure = Structure::try_from(child.try_clone().ok()?).ok()?;
                let child = raw_node_from_structure(structure)?;
                parse_node(&child, depth + 1)
            })
            .collect();
    }
    Some(tree)
}

/// Type the `(ia{sv}av)` structure of one layout node.
fn raw_node_from_structure(structure: Structure<'_>) -> Option<RawNode> {
    let fields = structure.fields();
    let [id, properties, children] = fields else {
        return None;
    };
    Some((
        i32::try_from(id).ok()?,
        property_map(properties)?,
        Vec::<OwnedValue>::try_from(children.try_clone().ok()?).ok()?,
    ))
}

/// Type an `a{sv}` property map.
///
/// Dict entries are variant-wrapped by construction, so the wrapper is peeled
/// before the value is owned (the wire deserializer hands out inner values).
fn property_map(value: &Value<'_>) -> Option<HashMap<String, OwnedValue>> {
    let dict = Dict::try_from(value).ok()?;
    let mut map = HashMap::new();
    for (key, value) in dict.iter() {
        let value = match value {
            Value::Value(inner) => inner.as_ref(),
            value => value,
        };
        map.insert(
            String::try_from(key).ok()?,
            OwnedValue::try_from(value).ok()?,
        );
    }
    Some(map)
}

fn string_property(properties: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let value = properties.get(key)?.try_clone().ok()?;
    String::try_from(value).ok()
}

fn bool_property(properties: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    let value = properties.get(key)?.try_clone().ok()?;
    bool::try_from(value).ok()
}

/// Remove DBusMenu mnemonic markers from a label.
///
/// A single `_` marks the mnemonic character and is dropped; `__` is an escaped
/// literal underscore. Apps that use a bare underscore literally lose it, which
/// is the price of the spec-compliant reading the renderer wants.
fn strip_mnemonics(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '_' {
            if chars.peek() == Some(&'_') {
                chars.next();
                out.push('_');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build one layout node with the wire signature `(ia{sv}av)`.
    fn node_value(
        id: i32,
        properties: Vec<(&str, Value<'static>)>,
        children: Vec<Value<'static>>,
    ) -> Value<'static> {
        let properties: HashMap<String, Value<'static>> = properties
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect();
        Value::from((id, properties, children))
    }

    /// Parse a fixture exactly like a child variant off the bus: through the
    /// `(ia{sv}av)` structure.
    fn parse(value: Value<'static>) -> MenuTree {
        let structure = Structure::try_from(value).expect("layout structure");
        parse_layout(&raw_node_from_structure(structure).expect("layout node"))
    }

    /// A cachy-update-style menu: header, a packages submenu, a separator-like
    /// empty item, disabled status lines, and an actionable entry.
    fn cachy_menu() -> Value<'static> {
        let packages = node_value(
            10,
            vec![
                ("label", Value::from("Paquetes (9)")),
                ("children-display", Value::from("submenu")),
            ],
            vec![
                node_value(
                    11,
                    vec![("label", Value::from("rust 1:1.100.1-2 -> 1:1.101.0-1"))],
                    vec![],
                ),
                node_value(12, vec![("label", Value::from("_Reiniciar servicio"))], vec![]),
                node_value(
                    13,
                    vec![
                        ("label", Value::from("lazygit 0.68.0-1.1 -> 0.69.0-1.1")),
                        ("enabled", Value::from(false)),
                    ],
                    vec![],
                ),
            ],
        );
        node_value(
            0,
            vec![("children-display", Value::from("submenu"))],
            vec![
                node_value(
                    9,
                    vec![("label", Value::from("9 actualizaciones disponibles"))],
                    vec![],
                ),
                packages,
                node_value(20, vec![], vec![]),
                node_value(
                    21,
                    vec![
                        ("label", Value::from("Última comprobación hace 1h 33min 39s")),
                        ("enabled", Value::from(false)),
                    ],
                    vec![],
                ),
                node_value(24, vec![("label", Value::from("Ejecutar Cachy-Update"))], vec![]),
            ],
        )
    }

    #[test]
    fn get_layout_fixture_is_parsed_into_a_nested_tree() {
        let tree = parse(cachy_menu());
        assert_eq!(tree.id, ROOT_ID);
        assert_eq!(tree.label, "", "the root has no label");
        assert!(tree.enabled);
        assert!(tree.submenu);
        assert!(tree.opens_submenu());
        assert_eq!(tree.children.len(), 5);

        let header = &tree.children[0];
        assert_eq!(header.id, 9);
        assert_eq!(header.label, "9 actualizaciones disponibles");
        assert!(!header.opens_submenu());

        let packages = tree.find(10).expect("packages submenu");
        assert_eq!(packages.label, "Paquetes (9)");
        assert!(packages.opens_submenu());
        assert_eq!(packages.children.len(), 3);
        assert_eq!(packages.children[0].label, "rust 1:1.100.1-2 -> 1:1.101.0-1");
    }

    #[test]
    fn nested_labels_strip_mnemonics() {
        let tree = parse(cachy_menu());
        assert_eq!(
            tree.find(12).expect("nested item").label,
            "Reiniciar servicio"
        );
    }

    #[test]
    fn labels_strip_mnemonics_and_keep_escaped_underscores() {
        assert_eq!(strip_mnemonics("_Abrir"), "Abrir");
        assert_eq!(strip_mnemonics("Guardar _como"), "Guardar como");
        assert_eq!(strip_mnemonics("A__B"), "A_B");
        assert_eq!(strip_mnemonics("trailing_"), "trailing");
        assert_eq!(strip_mnemonics("sin_mnemonic"), "sinmnemonic");
        assert_eq!(strip_mnemonics(""), "");
    }

    #[test]
    fn disabled_items_are_marked_at_every_level() {
        let tree = parse(cachy_menu());
        assert!(tree.find(9).expect("header").enabled);
        assert!(!tree.find(13).expect("nested update").enabled);
        assert!(!tree.find(21).expect("status line").enabled);
        assert!(tree.find(24).expect("action").enabled);
        // A disabled parent does not rewrite its children: DBusMenu `enabled`
        // is per item, never inherited.
        let disabled_root = parse(node_value(
            0,
            vec![("enabled", Value::from(false))],
            vec![node_value(1, vec![("label", Value::from("child"))], vec![])],
        ));
        assert!(!disabled_root.enabled);
        assert!(disabled_root.children[0].enabled);
    }

    #[test]
    fn children_display_marks_submenus() {
        let declared = parse(node_value(
            0,
            vec![("children-display", Value::from("submenu"))],
            vec![],
        ));
        assert!(declared.submenu);
        assert!(declared.opens_submenu(), "lazily filled submenu still opens");

        let implicit = parse(node_value(
            0,
            vec![],
            vec![node_value(1, vec![("label", Value::from("only child"))], vec![])],
        ));
        assert!(!implicit.submenu);
        assert!(implicit.opens_submenu(), "children imply a submenu");

        let leaf = parse(node_value(0, vec![("label", Value::from("leaf"))], vec![]));
        assert!(!leaf.opens_submenu());
    }

    #[test]
    fn missing_or_wrongly_typed_properties_degrade() {
        let tree = parse(node_value(
            5,
            vec![
                ("label", Value::from(42i32)),
                ("enabled", Value::from("yes")),
                ("children-display", Value::from(1i32)),
            ],
            vec![],
        ));
        assert_eq!(tree.id, 5);
        assert_eq!(tree.label, "");
        assert!(tree.enabled, "enabled defaults to true");
        assert!(!tree.opens_submenu());

        let bare = parse(node_value(6, vec![], vec![]));
        assert_eq!(bare.id, 6);
        assert_eq!(bare.label, "");
        assert!(bare.enabled);
    }

    #[test]
    fn wire_ids_are_int32_and_the_model_stores_u32() {
        let tree = parse(node_value(7, vec![("label", Value::from("id"))], vec![]));
        assert_eq!(tree.id, 7u32);

        // Negative ids are protocol violations and are dropped.
        let tree = parse(node_value(
            0,
            vec![],
            vec![
                node_value(-1, vec![("label", Value::from("bad"))], vec![]),
                node_value(3, vec![("label", Value::from("good"))], vec![]),
            ],
        ));
        assert_eq!(
            tree.children.iter().map(|child| child.id).collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    fn recursion_is_capped() {
        fn chain(depth: usize) -> Value<'static> {
            let id = depth as i32;
            if depth == 0 {
                node_value(id, vec![], vec![])
            } else {
                node_value(id, vec![], vec![chain(depth - 1)])
            }
        }
        fn tree_depth(tree: &MenuTree) -> usize {
            1 + tree
                .children
                .iter()
                .map(tree_depth)
                .max()
                .unwrap_or_default()
        }

        let tree = parse(chain(64));
        assert_eq!(tree_depth(&tree), MAX_DEPTH + 1);
    }

    #[test]
    fn click_event_maps_the_item_id() {
        let (id, event_id, data, timestamp) = event_args(wire_id(24).expect("id fits"));
        assert_eq!(id, 24);
        assert_eq!(event_id, "clicked");
        assert_eq!(data, Value::from(0i32));
        assert_eq!(timestamp, 0);

        assert_eq!(wire_id(ROOT_ID).expect("root fits"), 0);
        assert!(wire_id(u32::MAX).is_err(), "ids above int32 are rejected");
    }

    #[test]
    fn menu_signals_are_classified() {
        assert_eq!(
            classify_signal(Some("LayoutUpdated")),
            MenuSignalKind::Updated
        );
        assert_eq!(
            classify_signal(Some("ItemsPropertiesUpdated")),
            MenuSignalKind::Updated
        );
        assert_eq!(
            classify_signal(Some("ItemActivationRequested")),
            MenuSignalKind::ActivationRequested
        );
        assert_eq!(classify_signal(Some("Event")), MenuSignalKind::Other);
        assert_eq!(classify_signal(None), MenuSignalKind::Other);
    }
}
