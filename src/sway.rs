//! Sway IPC backend: the binary i3 protocol over `$SWAYSOCK`, mapped onto
//! the exact types the shell already consumes (F17 T1, S2).
//!
//! The bar keeps ONE typed apply path ([`crate::niri::NiriEvent`] through
//! `apply_niri_event`): this module converts sway's queries and events into
//! those same types, so the render model, the focused-app island, the
//! per-output chips and the auto-hide rule are all compositor-agnostic.
//! Selection is environmental and re-read per use: `SWAYSOCK` set means
//! sway, otherwise `NIRI_SOCKET` means niri; with neither, or with an
//! unreachable socket, the shell degrades (one log line, no stream) and
//! never exits.
//!
//! Wire format (sway-ipc(7)): every message is the magic string `i3-ipc`,
//! a u32 little-endian payload length, a u32 little-endian type, then the
//! payload. Requests 0 RUN_COMMAND / 1 GET_WORKSPACES / 2 SUBSCRIBE /
//! 4 GET_TREE and events 0x80000000 workspace / 0x80000001 output /
//! 0x80000003 window / 0x80000006 shutdown are the only types spoken.
//!
//! Auto-hide semantics under sway: a tiled (non-floating) leaf container's
//! node `rect` maps onto the `tile_size` field the F6 rule already reads,
//! so the bar hides when the focused tiled window spans ≥95% of its
//! output's logical width — floating windows never carry a layout and can
//! never trigger the hide. Every sway event that can move or resize a
//! window (workspace focus/init/empty/move, window new/focus/move/
//! floating/fullscreen/urgent) re-derives the tree, refreshing the rects;
//! `title` and `close` are patched in place because they carry no
//! geometry change.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::niri;

/// Message types of the i3 protocol (sway-ipc(7)).
pub const RUN_COMMAND: u32 = 0;
pub const GET_WORKSPACES: u32 = 1;
pub const SUBSCRIBE: u32 = 2;
pub const GET_TREE: u32 = 4;
/// Event types are message types with the high bit set.
pub const EVENT_WORKSPACE: u32 = 0x8000_0000;
pub const EVENT_OUTPUT: u32 = 0x8000_0001;
pub const EVENT_WINDOW: u32 = 0x8000_0003;
pub const EVENT_SHUTDOWN: u32 = 0x8000_0006;
pub const EVENT_TICK: u32 = 0x8000_0007;

/// Hard bound on every IPC payload read: the length field is validated
/// BEFORE any buffer is allocated, so a corrupted or hostile header can
/// never make the bar allocate unbounded memory.
pub const MAX_PAYLOAD: u32 = 16 * 1024 * 1024;

/// The magic every i3-protocol frame starts with (sway-ipc(7)).
const MAGIC: &[u8; 6] = b"i3-ipc";

/// Bound on every query/command round trip (connect, write, read): a
/// wedged compositor costs each call at most this long, off the UI thread.
const IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// A lost stream reconnects this many times before giving up (each cycle
/// re-subscribes and re-snapshots, so a restarted compositor heals).
const RECONNECT_ATTEMPTS: u32 = 3;
const RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// Everything the IPC can fail with. `Unreachable` covers connect errors
/// (missing socket, refused); `Protocol` covers framing and bad replies.
#[derive(Debug)]
pub enum SwayError {
    Unreachable(String),
    Io(std::io::Error),
    Protocol(String),
}

impl std::fmt::Display for SwayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SwayError::Unreachable(what) => write!(f, "sway IPC unreachable: {what}"),
            SwayError::Io(e) => write!(f, "sway IPC io error: {e}"),
            SwayError::Protocol(what) => write!(f, "sway IPC protocol error: {what}"),
        }
    }
}

impl std::error::Error for SwayError {}

impl From<std::io::Error> for SwayError {
    fn from(e: std::io::Error) -> Self {
        SwayError::Io(e)
    }
}

impl From<serde_json::Error> for SwayError {
    fn from(e: serde_json::Error) -> Self {
        SwayError::Protocol(format!("json: {e}"))
    }
}

/// Writes one framed message: magic, u32 LE payload length, u32 LE type,
/// payload.
fn write_frame(mut stream: &UnixStream, msg_type: u32, payload: &[u8]) -> std::io::Result<()> {
    let mut head = Vec::with_capacity(14);
    head.extend_from_slice(MAGIC);
    head.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    head.extend_from_slice(&msg_type.to_le_bytes());
    stream.write_all(&head)?;
    stream.write_all(payload)
}

/// Reads one framed message, bounding the payload BEFORE allocating.
/// Framing violations (bad magic, oversized length) are `InvalidData`.
fn read_frame(reader: &mut impl Read) -> std::io::Result<(u32, Vec<u8>)> {
    let mut head = [0u8; 14];
    reader.read_exact(&mut head)?;
    if &head[..6] != MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad i3-ipc magic",
        ));
    }
    let len = u32::from_le_bytes(head[6..10].try_into().expect("6..10 is 4 bytes"));
    let msg_type = u32::from_le_bytes(head[10..14].try_into().expect("10..14 is 4 bytes"));
    if len > MAX_PAYLOAD {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("payload length {len} exceeds the {MAX_PAYLOAD} bound"),
        ));
    }
    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload)?;
    Ok((msg_type, payload))
}

/// One connection to the sway IPC socket: framed request/reply round
/// trips, then an unbounded event read loop (events are push, never
/// polled).
pub struct SwayIpc {
    stream: UnixStream,
}

impl SwayIpc {
    pub fn connect(path: &str) -> Result<Self, SwayError> {
        // Bounded nonblocking connect (the niri_connect_bounded posture):
        // a listener with a full backlog can block a std connect FOREVER,
        // and nothing compositor-bound may stall the shell (verifier #1).
        let addr = match rustix::net::SocketAddrUnix::new(path) {
            Ok(addr) => addr,
            Err(e) => return Err(SwayError::Unreachable(format!("{path}: bad socket path: {e}"))),
        };
        let fd = match rustix::net::socket_with(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::STREAM,
            rustix::net::SocketFlags::NONBLOCK | rustix::net::SocketFlags::CLOEXEC,
            None,
        ) {
            Ok(fd) => fd,
            Err(e) => return Err(SwayError::Unreachable(format!("socket: {e}"))),
        };
        if let Err(error) = rustix::net::connect(&fd, &addr) {
            if error != rustix::io::Errno::INPROGRESS {
                return Err(SwayError::Unreachable(format!("{path}: {error}")));
            }
            let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::OUT)];
            let wait = rustix::event::Timespec {
                tv_sec: IPC_TIMEOUT.as_secs() as _,
                tv_nsec: 0,
            };
            if rustix::event::poll(&mut fds, Some(&wait)) != Ok(1)
                || rustix::net::sockopt::socket_error(&fd) != Ok(Ok(()))
            {
                return Err(SwayError::Unreachable(format!("{path}: connect timed out or refused")));
            }
        }
        let stream = UnixStream::from(fd);
        stream
            .set_nonblocking(false)
            .and_then(|_| stream.set_read_timeout(Some(IPC_TIMEOUT)))
            .and_then(|_| stream.set_write_timeout(Some(IPC_TIMEOUT)))
            .map_err(|e| SwayError::Unreachable(format!("{path}: {e}")))?;
        Ok(SwayIpc { stream })
    }

    /// One framed round trip: write the request, read exactly one reply.
    /// Timeouts bound the wait; the reply payload length is bounded.
    pub fn roundtrip(&mut self, msg_type: u32, payload: &[u8]) -> Result<Vec<u8>, SwayError> {
        self.stream.set_write_timeout(Some(IPC_TIMEOUT))?;
        self.stream.set_read_timeout(Some(IPC_TIMEOUT))?;
        write_frame(&self.stream, msg_type, payload)?;
        // i3 replies echo the request type in the header: anything else
        // is not the answer to THIS request (verifier #2 — a frame
        // slipped in ahead of the reply must never decode as the answer).
        let (reply_type, reply) = read_frame(&mut self.stream).map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidData => {
                SwayError::Protocol(e.to_string())
            }
            _ => SwayError::Io(e),
        })?;
        if reply_type != msg_type {
            return Err(SwayError::Protocol(format!(
                "reply type {reply_type} does not match request {msg_type}"
            )));
        }
        Ok(reply)
    }

    /// SUBSCRIBE to the event set the bar consumes: workspace, window,
    /// output and shutdown. `{"success":false}` is a protocol error.
    pub fn subscribe(&mut self) -> Result<(), SwayError> {
        let reply = self.roundtrip(
            SUBSCRIBE,
            br#"["workspace","window","output","shutdown"]"#,
        )?;
        let value: serde_json::Value = serde_json::from_slice(&reply)?;
        if value.get("success").and_then(|v| v.as_bool()) != Some(true) {
            return Err(SwayError::Protocol(format!(
                "subscribe rejected: {value}"
            )));
        }
        Ok(())
    }

    /// RUN_COMMAND: returns one success flag per reply sway produced.
    pub fn run_command(&mut self, command: &str) -> Result<Vec<bool>, SwayError> {
        let reply = self.roundtrip(RUN_COMMAND, command.as_bytes())?;
        let replies: Vec<SwayCommandReply> = serde_json::from_slice(&reply)?;
        Ok(replies.into_iter().map(|r| r.success).collect())
    }
}

/// One RUN_COMMAND reply element (sway-ipc(7)).
#[derive(Debug, Deserialize)]
struct SwayCommandReply {
    #[serde(default)]
    success: bool,
}

/// The sway workspace object of GET_WORKSPACES and workspace events,
/// trimmed to the fields the bar maps. `id` is sway's stable workspace id
/// (absent on i3); `num` is -1 for named workspaces.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SwayWorkspace {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub num: i32,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub urgent: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SwayRect {
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
}

/// i3/X11 window identity: sway fills it for XWayland windows, where
/// `app_id` is null — the class is the fallback the island renders.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SwayWindowProperties {
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub instance: Option<String>,
}

/// One node of GET_TREE (recursive). Every field defaults so a future
/// sway payload can never break parsing (the niri parsing posture).
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct SwayNode {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "type", default)]
    pub node_type: Option<String>,
    #[serde(default)]
    pub num: Option<i32>,
    #[serde(default)]
    pub rect: Option<SwayRect>,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub urgent: bool,
    #[serde(default)]
    pub app_id: Option<String>,
    /// X11 window id (XWayland leaves).
    #[serde(default)]
    pub window: Option<u64>,
    #[serde(default)]
    pub window_properties: Option<SwayWindowProperties>,
    #[serde(default)]
    pub pid: Option<i32>,
    /// The client shell protocol ("xdg_shell" / "xwayland" on sway).
    #[serde(default)]
    pub shell: Option<String>,
    /// Focus stack of child ids: the head is the most recently focused.
    #[serde(default)]
    pub focus: Vec<u64>,
    #[serde(default)]
    pub nodes: Vec<SwayNode>,
    #[serde(default)]
    pub floating_nodes: Vec<SwayNode>,
}

/// Whether one tree node is an actual window leaf: a tiling or floating
/// container with no children carrying wayland (`app_id`) or X11
/// (`window` / `window_properties`) identity. Splits, outputs, workspace
/// shells and dock areas (swaybar) never match.
pub fn is_window_leaf(node: &SwayNode) -> bool {
    matches!(node.node_type.as_deref(), Some("con") | Some("floating_con"))
        && node.nodes.is_empty()
        && node.floating_nodes.is_empty()
        && (node.app_id.is_some()
            || node.window.is_some()
            || node.window_properties.is_some()
            // Advisory: some Wayland clients never set app_id (their
            // shell protocol is the only identity), and pid covers the
            // rest — a real window's title and tile rect must reach the
            // model even when no app name is resolvable.
            || node.pid.is_some()
            || node.shell.is_some())
}

/// Whether an output holds only hidden scratchpad containers (i3 compat).
fn is_scratchpad_output(name: Option<&str>) -> bool {
    name.is_some_and(|n| n.starts_with("__i3"))
}

/// Whether one tree workspace node IS the GET_WORKSPACES entry: the
/// stable sway id is the key — every named workspace carries num = -1,
/// so number-based matching aliased every named workspace with the first
/// one found, even across outputs (verifier #3). Number only for
/// numbered workspaces (i3 replies carry no id), name last.
fn tree_workspace_matches(node: &SwayNode, ws: &SwayWorkspace) -> bool {
    if let Some(id) = ws.id {
        return node.id == id;
    }
    if ws.num >= 0 {
        return node.num == Some(ws.num);
    }
    ws.name.is_some() && node.name == ws.name
}

fn find_tree_workspace<'a>(tree: &'a SwayNode, ws: &SwayWorkspace) -> Option<&'a SwayNode> {
    for output in &tree.nodes {
        if is_scratchpad_output(output.name.as_deref()) {
            continue;
        }
        for node in &output.nodes {
            if node.node_type.as_deref() != Some("workspace") {
                continue;
            }
            if tree_workspace_matches(node, ws) {
                return Some(node);
            }
        }
    }
    None
}

/// Walks a workspace's focus stack head down to its window leaf: sway's
/// per-workspace remembered focus — the `active_window_id` the chips and
/// the focused-app island read (niri exposes it per workspace; sway
/// exposes the stack instead).
fn focus_head_leaf(node: &SwayNode) -> Option<u64> {
    let mut current = node;
    loop {
        let head = *current.focus.first()?;
        let child = current
            .nodes
            .iter()
            .chain(current.floating_nodes.iter())
            .find(|child| child.id == head)?;
        if is_window_leaf(child) {
            return Some(child.id);
        }
        current = child;
    }
}

/// Maps GET_WORKSPACES + the tree onto the bar's per-output chips:
/// sway's `visible` is the per-output active flag (niri's `is_active`),
/// sway's `focused` is the one global focus (niri's `is_focused`), and
/// `active_window_id` comes from the tree workspace's focus-stack head.
/// The stable chip id is sway's workspace `id`, falling back to the
/// number (or a synthetic high slot for i3-style workspaces without one).
pub fn convert_workspaces(raw: &[SwayWorkspace], tree: &SwayNode) -> Vec<niri::Workspace> {
    let mut unnamed_rank: HashMap<String, u64> = HashMap::new();
    raw.iter()
        .enumerate()
        .map(|(index, ws)| {
            let output = ws.output.clone().unwrap_or_default();
            let idx = if ws.num >= 1 {
                ws.num as u64
            } else {
                let rank = unnamed_rank.entry(output.clone()).or_insert(0);
                *rank += 1;
                *rank
            };
            let id = ws.id.unwrap_or_else(|| {
                if ws.num >= 1 {
                    ws.num as u64
                } else {
                    // i3-style: no id and no number — a deterministic
                    // synthetic that can never collide with sway ids.
                    0x4000_0000_0000_0000 + index as u64
                }
            });
            let active_window_id =
                find_tree_workspace(tree, ws).and_then(focus_head_leaf);
            niri::Workspace {
                id,
                idx,
                name: ws.name.clone(),
                output,
                is_urgent: ws.urgent,
                // `visible` = shown on ITS output (niri's per-output
                // `is_active`); `focused` = the ONE global focus.
                is_active: ws.visible,
                is_focused: ws.focused,
                active_window_id,
            }
        })
        .collect()
}

/// One tree node → the bar's window model. Floating containers carry NO
/// layout: the full-width auto-hide rule can never trigger on them. Tiled
/// leaves map their node `rect` onto `tile_size` — sway's own tile
/// geometry, the same field niri's layout events feed.
fn node_to_window(node: &SwayNode, workspace_id: Option<u64>) -> Option<niri::Window> {
    if !is_window_leaf(node) {
        return None;
    }
    let floating = node.node_type.as_deref() == Some("floating_con");
    Some(niri::Window {
        id: node.id,
        title: node.name.clone(),
        // XWayland leaves have a null app_id: the class (then instance)
        // is the fallback the focused-app island renders.
        app_id: node
            .app_id
            .clone()
            .or_else(|| {
                node.window_properties
                    .as_ref()
                    .and_then(|props| props.class.clone())
            })
            .or_else(|| {
                node.window_properties
                    .as_ref()
                    .and_then(|props| props.instance.clone())
            }),
        pid: node.pid,
        workspace_id,
        is_focused: node.focused,
        is_urgent: node.urgent,
        layout: (!floating).then(|| niri::WindowLayout {
            tile_size: node
                .rect
                .as_ref()
                .map(|r| (r.width as f64, r.height as f64)),
        }),
    })
}

fn collect_windows(node: &SwayNode, workspace_id: Option<u64>, out: &mut Vec<niri::Window>) {
    if is_window_leaf(node) {
        if let Some(window) = node_to_window(node, workspace_id) {
            out.push(window);
        }
        return;
    }
    for child in node.nodes.iter().chain(node.floating_nodes.iter()) {
        collect_windows(child, workspace_id, out);
    }
}

/// Collects every window leaf of the tree into the bar's windows model.
/// `workspace_of_node` maps a tree workspace node id onto the chip id of
/// the matching GET_WORKSPACES entry (windows carry `workspace_id` so the
/// focused-app island can resolve per output).
pub fn convert_tree_windows(
    tree: &SwayNode,
    workspace_of_node: &HashMap<u64, u64>,
) -> Vec<niri::Window> {
    let mut windows = Vec::new();
    for output in &tree.nodes {
        if is_scratchpad_output(output.name.as_deref()) {
            continue;
        }
        for node in &output.nodes {
            if node.node_type.as_deref() != Some("workspace") {
                continue;
            }
            let workspace_id = workspace_of_node.get(&node.id).copied();
            collect_windows(node, workspace_id, &mut windows);
        }
    }
    windows
}

/// The id of the globally focused window leaf, if any (niri's
/// WindowFocusChanged equivalent, straight from the tree).
pub fn focused_window_id(tree: &SwayNode) -> Option<u64> {
    for output in &tree.nodes {
        if is_scratchpad_output(output.name.as_deref()) {
            continue;
        }
        for node in &output.nodes {
            if let Some(id) = focused_leaf_in(node) {
                return Some(id);
            }
        }
    }
    None
}

fn focused_leaf_in(node: &SwayNode) -> Option<u64> {
    if node.focused && is_window_leaf(node) {
        return Some(node.id);
    }
    for child in node.nodes.iter().chain(node.floating_nodes.iter()) {
        if let Some(id) = focused_leaf_in(child) {
            return Some(id);
        }
    }
    None
}

/// How one workspace click focuses under sway: by number when the
/// workspace has one (`workspace number N` is positional-free — it lands
/// wherever that workspace lives, like niri's id reference), otherwise by
/// its quoted name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwayWsKey {
    Number(u32),
    Name(String),
}

/// The registry of workspace chip id → focus key, refreshed by every
/// derivation so the focus worker can translate a click's stable id into
/// the sway command without a round trip.
static WORKSPACE_KEYS: std::sync::OnceLock<Mutex<HashMap<u64, SwayWsKey>>> =
    std::sync::OnceLock::new();

fn workspace_keys() -> std::sync::MutexGuard<'static, HashMap<u64, SwayWsKey>> {
    let mutex = WORKSPACE_KEYS.get_or_init(|| Mutex::new(HashMap::new()));
    // A panicked reader must never take the bar down: keep going with
    // whatever state is recoverable.
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records the id → focus key of every workspace that carries one.
/// A number shared by more than one live workspace ("1:web" and
/// "1:mail" both carry num = 1) is ambiguous — `workspace number N`
/// would focus the first of them — so every sharer keys on its quoted
/// full name; unique numbers keep the positional-free number form.
/// `chips` are ignored — the raw reply is the authority.
pub fn record_workspace_keys(raw: &[SwayWorkspace]) {
    let mut shared: HashMap<i32, u32> = HashMap::new();
    for ws in raw {
        if ws.num >= 1 {
            *shared.entry(ws.num).or_insert(0) += 1;
        }
    }
    let mut keys = workspace_keys();
    for ws in raw {
        let Some(id) = ws.id else { continue };
        let key = if ws.num >= 1 && shared.get(&ws.num).copied().unwrap_or(0) == 1 {
            SwayWsKey::Number(ws.num as u32)
        } else {
            match ws.name.clone() {
                Some(name) => SwayWsKey::Name(name),
                None => continue,
            }
        };
        keys.insert(id, key);
    }
}

pub fn workspace_key(id: u64) -> Option<SwayWsKey> {
    workspace_keys().get(&id).cloned()
}

/// i3 command quoting: a double-quoted string with backslashes and
/// quotes escaped (workspace and output names are user data).
pub fn quote_i3(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 2);
    out.push('"');
    for c in word.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `$SWAYSOCK`, exactly the variable sway's own clients honor. `None`
/// when unset — and the niri backend is tried instead, never this one.
pub fn socket_path() -> Option<String> {
    std::env::var("SWAYSOCK")
        .ok()
        .filter(|path| !path.is_empty())
}

/// The stream thread's derived state: which chip each known window
/// belongs to (title patches carry no workspace, so the last derivation
/// supplies it), refreshed on every tree re-derivation.
#[derive(Default)]
pub struct SwayState {
    /// window leaf id → workspace chip id, from the last derivation.
    window_of_ws: HashMap<u64, u64>,
}

/// The workspace-node → chip-id map one derivation feeds the window
/// collector (matched by workspace number).
fn workspace_node_map(
    raw: &[SwayWorkspace],
    tree: &SwayNode,
) -> HashMap<u64, u64> {
    let mut map = HashMap::new();
    for output in &tree.nodes {
        if is_scratchpad_output(output.name.as_deref()) {
            continue;
        }
        for node in &output.nodes {
            if node.node_type.as_deref() != Some("workspace") {
                continue;
            }
            if let Some(ws) = raw.iter().find(|ws| tree_workspace_matches(node, ws)) {
                if let Some(id) = ws.id {
                    map.insert(node.id, id);
                }
            }
        }
    }
    map
}

impl SwayState {
    /// One full re-derivation: GET_WORKSPACES + GET_TREE mapped onto the
    /// three synthesized niri events (workspaces, windows, focus).
    pub fn derive(&mut self, ipc: &mut SwayIpc) -> Result<Vec<niri::NiriEvent>, SwayError> {
        let raw: Vec<SwayWorkspace> =
            serde_json::from_slice(&ipc.roundtrip(GET_WORKSPACES, b"")?)?;
        let tree: SwayNode = serde_json::from_slice(&ipc.roundtrip(GET_TREE, b"")?)?;
        let chips = convert_workspaces(&raw, &tree);
        record_workspace_keys(&raw);
        let windows = convert_tree_windows(&tree, &workspace_node_map(&raw, &tree));
        self.window_of_ws = windows
            .iter()
            .filter_map(|win| win.workspace_id.map(|ws| (win.id, ws)))
            .collect();
        let focused = focused_window_id(&tree);
        Ok(vec![
            niri::NiriEvent::WorkspacesChanged(chips),
            niri::NiriEvent::WindowsChanged(windows),
            niri::NiriEvent::WindowFocusChanged(focused),
        ])
    }

    /// Maps one live sway event onto synthesized niri events. `None`
    /// means the compositor is shutting down: the stream must stop, not
    /// reconnect. Every re-derivation rides a FRESH, never-subscribed
    /// query connection (verifier #2: the subscribed socket carries
    /// events only, so no pushed frame can be mistaken for a query
    /// reply). Round-trip cost per event: workspace focus/init/empty/
    /// move and window new/focus/move/floating/fullscreen/urgent
    /// re-derive (GET_WORKSPACES + GET_TREE); urgent workspace, window
    /// title and window close patch in place where they carry the whole
    /// truth — close re-derives AFTER the removal (verifier #4: the
    /// survivors re-tiled, their old rects would starve the auto-hide
    /// rule).
    pub fn on_ipc_event(
        &mut self,
        path: &str,
        event_type: u32,
        value: &serde_json::Value,
    ) -> Result<Option<Vec<niri::NiriEvent>>, SwayError> {
        match event_type {
            EVENT_WORKSPACE => {
                let change = value.get("change").and_then(|v| v.as_str()).unwrap_or("");
                if change == "urgent" {
                    // Urgency rides fully in the event payload, exactly
                    // like niri's WorkspaceUrgencyChanged.
                    let current: Option<SwayWorkspace> = value
                        .get("current")
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    let event = current
                        .as_ref()
                        .and_then(|ws| ws.id)
                        .map(|id| niri::NiriEvent::WorkspaceUrgencyChanged {
                            id,
                            urgent: current.as_ref().is_some_and(|ws| ws.urgent),
                        });
                    return Ok(Some(event.into_iter().collect()));
                }
                Ok(Some(self.derive_on(path)?))
            }
            EVENT_WINDOW => {
                let change = value.get("change").and_then(|v| v.as_str()).unwrap_or("");
                let container: Option<SwayNode> = value
                    .get("container")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                match (change, container) {
                    ("close", Some(node)) => {
                        self.window_of_ws.remove(&node.id);
                        // The removal FIRST: the shell's WindowClosed
                        // path clears the focused island, closes the
                        // popout and the menu. THEN a full re-derivation:
                        // sway re-tiled the survivors, and their stale
                        // rects would feed the auto-hide rule old
                        // geometry (verifier #4).
                        let mut events = vec![niri::NiriEvent::WindowClosed { id: node.id }];
                        events.extend(self.derive_on(path)?);
                        Ok(Some(events))
                    }
                    // A title change patches in place — the event carries
                    // no workspace, so the last derivation supplies it.
                    ("title", Some(node)) if self.window_of_ws.contains_key(&node.id) => {
                        let workspace_id = self.window_of_ws.get(&node.id).copied();
                        match node_to_window(&node, workspace_id) {
                            Some(win) => {
                                Ok(Some(vec![niri::NiriEvent::WindowOpenedOrChanged(win)]))
                            }
                            None => Ok(Some(self.derive_on(path)?)),
                        }
                    }
                    // new/focus/move/floating/fullscreen/urgent: geometry
                    // or per-output state may have moved — re-derive.
                    _ => Ok(Some(self.derive_on(path)?)),
                }
            }
            // Hotplug: the per-output chips refresh from a re-derivation.
            EVENT_OUTPUT => Ok(Some(self.derive_on(path)?)),
            // The compositor is going away: stop, keep the last frame.
            EVENT_SHUTDOWN => Ok(None),
            // tick/mode/binding/barconfig/input: parsed but unrendered.
            _ => Ok(Some(Vec::new())),
        }
    }

    /// One re-derivation on its own fresh query connection.
    fn derive_on(&mut self, path: &str) -> Result<Vec<niri::NiriEvent>, SwayError> {
        let mut query = SwayIpc::connect(path)?;
        self.derive(&mut query)
    }
}

/// What one stream cycle reports to the shell.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamOut {
    Event(niri::NiriEvent),
    /// The compositor is shutting down, or the socket gave up on us for
    /// good: keep the last frame (the shell never exits).
    Ended,
}

enum SessionEnd {
    /// The compositor announced shutdown: stop re-connecting.
    Shutdown,
    /// The connection died (EOF, io error, protocol error): reconnect.
    Lost,
}

/// How long a session must SURVIVE before its success resets the
/// reconnect budget (L8 S2 #3): a server that completes subscribe +
/// snapshot and then drops immediately is indistinguishable from a
/// broken one and must count against the bound.
const SESSION_SURVIVAL_MIN: Duration = Duration::from_secs(5);

/// Whether one ended session's outcome resets the reconnect budget:
/// only a session that established AND survived the minimum does — a
/// short-lived success is a handshake with a broken server, and the
/// accept-snapshot-close cycle must end in bounded degradation.
fn resets_reconnect_budget(established: bool, survived: Duration) -> bool {
    established && survived >= SESSION_SURVIVAL_MIN
}

/// One stream session: a SUBSCRIBED socket for events, fresh
/// never-subscribed query connections for every snapshot (verifier #2),
/// until shutdown or loss. The bool reports whether the session got
/// through subscribe + snapshot — the reconnect budget may only reset
/// after that (verifier #5).
fn stream_session(
    path: &str,
    state: &mut SwayState,
    out: &mut dyn FnMut(StreamOut),
) -> (SessionEnd, bool) {
    let mut events = match SwayIpc::connect(path) {
        Ok(events) => events,
        Err(_) => return (SessionEnd::Lost, false),
    };
    if events.subscribe().is_err() {
        return (SessionEnd::Lost, false);
    }
    // The startup snapshot rides its own query connection; only after it
    // succeeded is this session "established".
    let established = match SwayIpc::connect(path) {
        Ok(mut query) => match state.derive(&mut query) {
            Ok(snapshots) => {
                for event in snapshots {
                    out(StreamOut::Event(event));
                }
                true
            }
            Err(_) => false,
        },
        Err(_) => false,
    };
    if !established {
        return (SessionEnd::Lost, false);
    }
    loop {
        // Every mid-session query re-arms a bounded timeout on ITS OWN
        // connection; the subscribed event direction is push, so each
        // iteration goes back to a blocking read — an idle desktop must
        // never look lost.
        if events.stream.set_read_timeout(None).is_err() {
            return (SessionEnd::Lost, true);
        }
        let (event_type, payload) = match read_frame(&mut events.stream) {
            Ok(frame) => frame,
            Err(_) => return (SessionEnd::Lost, true),
        };
        let value: serde_json::Value = match serde_json::from_slice(&payload) {
            Ok(value) => value,
            Err(_) => continue, // a malformed event body is dropped, not fatal
        };
        match state.on_ipc_event(path, event_type, &value) {
            Ok(Some(events)) => {
                for event in events {
                    out(StreamOut::Event(event));
                }
            }
            Ok(None) => return (SessionEnd::Shutdown, true),
            Err(_) => return (SessionEnd::Lost, true),
        }
    }
}

/// The event-stream loop: subscribe + snapshot, map live events,
/// reconnect on loss. The failure budget covers BOTH failed connects and
/// sessions that never got through subscribe + snapshot — a server that
/// accepts and then drops (or rejects the snapshot) must end in bounded
/// degradation, so the budget resets ONLY once a session established
/// (verifier #5). Initial unreachable sockets and permanent failures end
/// the loop with one log line and [`StreamOut::Ended`] — never a process
/// exit.
pub fn run_stream(path: &str, out: &mut dyn FnMut(StreamOut)) {
    let mut state = SwayState::default();
    let mut failures = 0u32;
    loop {
        let started = Instant::now();
        match stream_session(path, &mut state, out) {
            (SessionEnd::Shutdown, _) => {
                out(StreamOut::Ended);
                return;
            }
            (SessionEnd::Lost, established) => {
                // L8 S2 #3: the budget resets only after a session that
                // established AND survived — a subscribe+snapshot-then-
                // drop server must never keep the loop alive forever.
                if resets_reconnect_budget(established, started.elapsed()) {
                    failures = 0;
                } else {
                    failures += 1;
                }
                if failures >= RECONNECT_ATTEMPTS {
                    eprintln!(
                        "oh-shell: sway IPC unavailable at {path}; the bar keeps running without workspace updates"
                    );
                    out(StreamOut::Ended);
                    return;
                }
                eprintln!("oh-shell: sway event stream lost; reconnecting");
            }
        }
        std::thread::sleep(RECONNECT_DELAY);
    }
}

/// One startup snapshot as synthesized niri events: GET_WORKSPACES +
/// GET_TREE → WorkspacesChanged, WindowsChanged, WindowFocusChanged (the
/// tree's focused leaf is the startup focus authority, like niri's).
pub fn snapshot_events(ipc: &mut SwayIpc) -> Result<Vec<niri::NiriEvent>, SwayError> {
    SwayState::default().derive(ipc)
}

/// One startup snapshot with an OVERALL deadline: the query runs on a
/// short-lived worker (its own connect is bounded too), and the caller
/// waits at most `overall` — a wedged compositor can stall focus
/// recovery by neither a missing connect timeout nor slow replies
/// (verifier #1). On deadline the call fails with one error; the worker
/// finishes on its own bounded schedule and its result is dropped.
pub fn snapshot_events_bounded(
    path: &str,
    overall: Duration,
) -> Result<Vec<niri::NiriEvent>, SwayError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_path = path.to_string();
    std::thread::Builder::new()
        .name("sway-snapshot".into())
        .spawn(move || {
            let result = SwayIpc::connect(&worker_path)
                .and_then(|mut ipc| snapshot_events(&mut ipc));
            let _ = tx.send(result);
        })
        .map_err(|_| SwayError::Unreachable("snapshot worker failed to spawn".into()))?;
    match rx.recv_timeout(overall) {
        Ok(result) => result,
        Err(_) => Err(SwayError::Unreachable(
            "snapshot deadline exceeded; keeping the current model".into(),
        )),
    }
}

/// The smallest workspace number ≥ `min` that NO output currently uses
/// (verifier #6: sway numbers are GLOBAL — reusing an existing number
/// would jump to another output's workspace instead of creating the
/// pad's workspace on the focused output). Named workspaces (num -1)
/// occupy no number.
pub fn free_workspace_number(raw: &[SwayWorkspace], min: u32) -> Option<u32> {
    let used: std::collections::HashSet<u32> = raw
        .iter()
        .filter_map(|ws| (ws.num >= 1).then_some(ws.num as u32))
        .collect();
    let mut candidate = min.max(1);
    // `used` is finite: the scan ends within |used| steps.
    while used.contains(&candidate) {
        candidate = candidate.checked_add(1)?;
    }
    Some(candidate)
}

/// One RUN_COMMAND to the socket at `path`, each call its own bounded
/// connection (the niri_send posture). `true` only when every reply
/// sway produced reports success.
pub fn sway_send(path: &str, command: &str) -> bool {
    let mut ipc = match SwayIpc::connect(path) {
        Ok(ipc) => ipc,
        Err(_) => return false,
    };
    match ipc.run_command(command) {
        Ok(replies) => !replies.is_empty() && replies.into_iter().all(|ok| ok),
        Err(_) => false,
    }
}

/// The sway command one registry key focuses with: numbers stay
/// positional-free (`workspace number N`), names go i3-quoted — an
/// exact-name match is the only unambiguous target when several
/// workspaces share a number (L8 S2 #2).
pub fn sway_workspace_focus_command(key: &SwayWsKey) -> String {
    match key {
        SwayWsKey::Number(number) => {
            format!("workspace --no-auto-back-and-forth number {number}")
        }
        SwayWsKey::Name(name) => format!("workspace --no-auto-back-and-forth {}", quote_i3(name)),
    }
}

/// Click-to-focus by stable chip id: resolves the registry key and sends
/// the positional-free sway command. An unknown id (the stream never
/// populated the registry) fails with one log line, never a panic.
pub fn focus_workspace_by_id(path: &str, id: u64) -> bool {
    // Advisory: --no-auto-back-and-forth — clicking the ACTIVE workspace
    // must stay put, never bounce back to the previous workspace.
    let command = match workspace_key(id) {
        Some(key) => sway_workspace_focus_command(&key),
        None => {
            eprintln!("oh-shell: no sway workspace known for id {id}; click dropped");
            return false;
        }
    };
    sway_send(path, &command)
}

/// The placeholder pad targeting (verifier #6): pad ordinals are
/// output-local, but sway numbers are global. ONE bounded connection
/// probes the live numbers, then sends ONE RUN_COMMAND payload — focus
/// the pad's own output, then create/focus the smallest number free
/// GLOBALLY (≥ the ordinal), which therefore lands on that output.
/// Sway answers one reply per `;` command, and both must succeed.
pub fn focus_placeholder(path: &str, output: &str, number: u32) -> bool {
    let mut ipc = match SwayIpc::connect(path) {
        Ok(ipc) => ipc,
        Err(_) => return false,
    };
    let target = match ipc.roundtrip(GET_WORKSPACES, b"") {
        Ok(reply) => serde_json::from_slice::<Vec<SwayWorkspace>>(&reply)
            .ok()
            .and_then(|raw| free_workspace_number(&raw, number)),
        Err(_) => None,
    };
    let Some(target) = target else {
        eprintln!("oh-shell: no free sway workspace number for pad {number}; click dropped");
        return false;
    };
    let command = format!(
        "focus output {}; workspace --no-auto-back-and-forth number {target}",
        quote_i3(output)
    );
    match ipc.roundtrip(RUN_COMMAND, command.as_bytes()) {
        Ok(replies) => serde_json::from_slice::<Vec<SwayCommandReply>>(&replies)
            .map(|replies| !replies.is_empty() && replies.iter().all(|r| r.success))
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    // ------------------------------------------------------------------
    // A fake sway IPC server over a temp UnixListener: scripted ops per
    // connection, binary i3 frames on the wire, everything the client
    // sends recorded for the wire-shape assertions. Never touches a real
    // session socket.
    // ------------------------------------------------------------------

    #[derive(Clone, Debug)]
    enum FakeOp {
        /// Read one request frame, record it, answer with this payload
        /// (the header echoes `request_type` like sway does).
        Reply(u32, &'static str),
        /// Write one event frame without reading anything first.
        Push(u32, &'static str),
        /// Drop the connection without notice (a lost stream).
        Close,
        /// Write a corrupted frame: a length field too big for the bound.
        OversizedReply(u32),
        /// Write a frame whose magic is wrong.
        BadMagicReply,
        /// Sleep before the next op (a quiet compositor gap).
        Gap(Duration),
        /// Switch the active connection slot: following ops talk to that
        /// connection (a fresh accept happens on first use).
        OnConn(usize),
    }

    /// Spawns the fake server; returns a handle whose join hands back
    /// every `(conn, type, payload)` the client sent, in order — `conn`
    /// is the connection slot the exchange rode (verifier #2 needs to
    /// see WHICH connection carried a query).
    fn spawn_fake(
        path: &str,
        ops: Vec<FakeOp>,
    ) -> std::thread::JoinHandle<Vec<(usize, u32, String)>> {
        let listener = UnixListener::bind(path).expect("bind fake sway socket");
        listener.set_nonblocking(true).expect("unblock fake listener");
        let ops: std::sync::Arc<Vec<FakeOp>> = std::sync::Arc::new(ops);
        let worker_ops = std::sync::Arc::clone(&ops);
        std::thread::spawn(move || {
            let mut received = Vec::new();
            let mut conns: Vec<Option<UnixStream>> = Vec::new();
            let mut active = 0usize;
            let ensure = |conns: &mut Vec<Option<UnixStream>>,
                          slot: usize,
                          listener: &UnixListener|
             -> Option<UnixStream> {
                while conns.len() <= slot {
                    conns.push(None);
                }
                if let Some(s) = conns[slot].take() {
                    return Some(s);
                }
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match listener.accept() {
                        Ok((s, _)) => {
                            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                            return Some(s);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return None;
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => return None,
                    }
                }
            };
            for op in worker_ops.iter() {
                match op {
                    FakeOp::OnConn(slot) => active = *slot,
                    FakeOp::Reply(reply_type, payload) => {
                        let Some(s) = ensure(&mut conns, active, &listener) else { break };
                        let mut reader = BufReader::new(&s);
                        match read_frame(&mut reader) {
                            Ok((rtype, payload)) => received.push((active, rtype, String::from_utf8_lossy(&payload).into_owned())),
                            Err(_) => break,
                        }
                        drop(reader);
                        if write_frame(&s, *reply_type, payload.as_bytes()).is_err() {
                            break;
                        }
                        conns[active] = Some(s);
                    }
                    FakeOp::Push(event_type, payload) => {
                        let Some(s) = ensure(&mut conns, active, &listener) else { break };
                        if write_frame(&s, *event_type, payload.as_bytes()).is_err() {
                            break;
                        }
                        conns[active] = Some(s);
                    }
                    FakeOp::Close => {
                        while conns.len() <= active {
                            conns.push(None);
                        }
                        conns[active] = None; // dropped: the client sees EOF
                    }
                    FakeOp::Gap(delay) => {
                        std::thread::sleep(*delay);
                    }
                    FakeOp::OversizedReply(len) => {
                        let Some(mut s) = ensure(&mut conns, active, &listener) else { break };
                        let mut head = Vec::with_capacity(14);
                        head.extend_from_slice(MAGIC);
                        head.extend_from_slice(&len.to_le_bytes());
                        head.extend_from_slice(&GET_WORKSPACES.to_le_bytes());
                        let _ = s.write_all(&head);
                        conns[active] = Some(s);
                    }
                    FakeOp::BadMagicReply => {
                        let Some(mut s) = ensure(&mut conns, active, &listener) else { break };
                        let mut head = Vec::with_capacity(14);
                        head.extend_from_slice(b"nope!!".as_slice());
                        head.extend_from_slice(&2u32.to_le_bytes());
                        head.extend_from_slice(&GET_WORKSPACES.to_le_bytes());
                        let _ = s.write_all(&head);
                        conns[active] = Some(s);
                    }
                }
            }
            received
        })
    }

    /// A unique socket path per test run (no cleanup, no collisions) —
    /// the same convention as main.rs's `ipc_socket_path`.
    fn fake_socket_path(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(
            "{}/oh-shell-sway-{tag}-{}-{nanos}",
            std::env::temp_dir().display(),
            std::process::id()
        )
    }

    // ------------------------------------------------------------------
    // Realistic payload fixtures, shaped after sway-ipc(7): two outputs,
    // one focused wayland leaf, one tiled sibling, one floating window,
    // one XWayland leaf with window_properties, one urgent workspace, a
    // swaybar dockarea node that must never become a window.
    // ------------------------------------------------------------------

    const WORKSPACES_TWO_OUTPUTS: &str = r#"[
        {"id":4,"num":1,"name":"1","visible":true,"focused":true,
         "rect":{"x":0,"y":26,"width":1920,"height":1054},"output":"DP-1","urgent":false},
        {"id":8,"num":2,"name":"2","visible":false,"focused":false,
         "rect":{"x":0,"y":26,"width":1920,"height":1054},"output":"DP-1","urgent":false},
        {"id":10,"num":3,"name":"3","visible":true,"focused":false,
         "rect":{"x":1920,"y":26,"width":1366,"height":718},"output":"HDMI-A-1","urgent":true}
    ]"#;

    const TREE_TWO_OUTPUTS: &str = r#"{
        "id":1,"name":"root","type":"root","focused":false,"urgent":false,
        "focus":[3,9],"nodes":[
            {"id":3,"name":"DP-1","type":"output","focused":false,"urgent":false,"focus":[5],"nodes":[
                {"id":5,"name":"topdock","type":"dockarea","focused":false,"urgent":false,
                 "focus":[],"nodes":[],"floating_nodes":[]},
                {"id":4,"num":1,"name":"1","type":"workspace","focused":false,"urgent":false,
                 "focus":[7,6],"nodes":[
                    {"id":6,"name":"Brave — YouTube","type":"con","app_id":"brave-browser",
                     "focused":false,"urgent":false,
                     "rect":{"x":0,"y":56,"width":960,"height":1024},
                     "nodes":[],"floating_nodes":[],"focus":[]},
                    {"id":7,"name":"Gentle Shell","type":"con","app_id":"dev.gentle-shell.gpui",
                     "focused":true,"urgent":false,
                     "rect":{"x":960,"y":56,"width":951,"height":1024},
                     "nodes":[],"floating_nodes":[],"focus":[]}
                 ],
                 "floating_nodes":[
                    {"id":14,"name":"Calculator","type":"floating_con",
                     "app_id":"org.gnome.Calculator","focused":false,"urgent":false,
                     "rect":{"x":800,"y":200,"width":320,"height":480},
                     "nodes":[],"floating_nodes":[],"focus":[]}
                 ]},
                {"id":8,"num":2,"name":"2","type":"workspace","focused":false,"urgent":false,
                 "focus":[],"nodes":[],"floating_nodes":[]}
            ],"floating_nodes":[]},
            {"id":9,"name":"HDMI-A-1","type":"output","focused":false,"urgent":false,"focus":[11],"nodes":[
                {"id":10,"num":3,"name":"3","type":"workspace","focused":false,"urgent":true,
                 "focus":[12],"nodes":[
                    {"id":12,"name":"st: nvim","type":"con","app_id":null,"window":4194308,
                     "window_properties":{"class":"st-256color","instance":"st"},
                     "focused":false,"urgent":false,
                     "rect":{"x":1920,"y":56,"width":1366,"height":688},
                     "nodes":[],"floating_nodes":[],"focus":[]}
                 ],"floating_nodes":[]}
            ],"floating_nodes":[]}
        ],"floating_nodes":[]
    }"#;

    /// The tree fixture with its workspace-node → chip id map, the input
    /// shape `convert_tree_windows` takes (matched by workspace num).
    fn tree_two_outputs() -> (SwayNode, HashMap<u64, u64>) {
        let tree: SwayNode = serde_json::from_str(TREE_TWO_OUTPUTS).expect("tree fixture parses");
        let raw: Vec<SwayWorkspace> =
            serde_json::from_str(WORKSPACES_TWO_OUTPUTS).expect("workspaces fixture parses");
        let mut map = HashMap::new();
        for output in &tree.nodes {
            for node in &output.nodes {
                if node.node_type.as_deref() == Some("workspace") {
                    if let Some(ws) = raw.iter().find(|ws| Some(ws.num) == node.num) {
                        map.insert(node.id, ws.id.unwrap_or(0));
                    }
                }
            }
        }
        (tree, map)
    }

    const EVENT_WORKSPACE_FOCUS: &str = r#"{"change":"focus","current":{"id":8,"num":2,"name":"2","output":"DP-1","focused":true,"visible":true,"urgent":false},"old":{"id":4,"num":1,"name":"1","output":"DP-1","focused":false,"visible":false,"urgent":false}}"#;

    const EVENT_WORKSPACE_URGENT: &str = r#"{"change":"urgent","current":{"id":10,"num":3,"name":"3","output":"HDMI-A-1","focused":false,"visible":true,"urgent":true}}"#;

    const EVENT_WINDOW_TITLE: &str = r#"{"change":"title","container":{"id":6,"name":"Nuevo título — Brave","type":"con","app_id":"brave-browser","focused":false,"urgent":false,"rect":{"x":0,"y":56,"width":960,"height":1024},"nodes":[],"floating_nodes":[],"focus":[]}}"#;

    const EVENT_WINDOW_CLOSE: &str = r#"{"change":"close","container":{"id":14,"name":"Calculator","type":"floating_con","app_id":"org.gnome.Calculator","focused":false,"urgent":false,"rect":{"x":800,"y":200,"width":320,"height":480},"nodes":[],"floating_nodes":[],"focus":[]}}"#;

    const EVENT_SHUTDOWN_EXIT: &str = r#"{"change":"exit"}"#;

    const EVENT_TICK_EVENT: &str = r#"{"first":false,"payload":""}"#;

    // ------------------------------------------------------------------
    // RED tests
    // ------------------------------------------------------------------

    #[test]
    fn roundtrip_speaks_the_binary_i3_frame() {
        let path = fake_socket_path("roundtrip");
        let server = spawn_fake(
            &path,
            vec![FakeOp::Reply(RUN_COMMAND, r#"[{"success": true}]"#)],
        );
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        let reply = ipc.roundtrip(RUN_COMMAND, b"exit").expect("roundtrip");
        assert_eq!(reply, br#"[{"success": true}]"#.to_vec());
        // The wire carried exactly one framed request: RUN_COMMAND, "exit".
        assert_eq!(server.join().unwrap(), vec![(0, RUN_COMMAND, "exit".to_string())]);
    }

    #[test]
    fn roundtrip_bounds_the_payload_length_before_allocating() {
        let path = fake_socket_path("oversize");
        let server = spawn_fake(&path, vec![FakeOp::OversizedReply(MAX_PAYLOAD + 1)]);
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        // A header claiming > MAX_PAYLOAD must error before any allocation.
        assert!(ipc.roundtrip(GET_WORKSPACES, b"").is_err());
        server.join().unwrap();
    }

    #[test]
    fn corrupt_magic_is_a_protocol_error() {
        let path = fake_socket_path("magic");
        let server = spawn_fake(&path, vec![FakeOp::BadMagicReply]);
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        assert!(matches!(
            ipc.roundtrip(GET_WORKSPACES, b""),
            Err(SwayError::Protocol(_))
        ));
        server.join().unwrap();
    }

    #[test]
    fn subscribe_rejects_a_false_handshake() {
        let path = fake_socket_path("subscribe");
        let server = spawn_fake(&path, vec![FakeOp::Reply(SUBSCRIBE, r#"{"success": false}"#)]);
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        assert!(ipc.subscribe().is_err());
        // The subscription listed exactly the event set the bar consumes.
        assert_eq!(
            server.join().unwrap(),
            vec![(
                0,
                SUBSCRIBE,
                r#"["workspace","window","output","shutdown"]"#.to_string()
            )]
        );
    }

    #[test]
    fn snapshot_maps_two_outputs_onto_the_shell_types() {
        let path = fake_socket_path("snapshot");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
            ],
        );
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        let events = snapshot_events(&mut ipc).expect("snapshot");
        server.join().unwrap();

        // Exactly the three synthesized events, in order.
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0], niri::NiriEvent::WorkspacesChanged(_)));
        assert!(matches!(events[1], niri::NiriEvent::WindowsChanged(_)));
        assert!(matches!(
            events[2],
            niri::NiriEvent::WindowFocusChanged(Some(7))
        ));

        let (tree, ws_of_node) = tree_two_outputs();
        let Some(niri::NiriEvent::WorkspacesChanged(chips)) = events.first().cloned() else {
            panic!("first event is WorkspacesChanged");
        };
        assert_eq!(chips.len(), 3);
        let dp1_1 = &chips[0];
        assert_eq!(dp1_1.id, 4);
        assert_eq!(dp1_1.idx, 1);
        assert_eq!(dp1_1.name.as_deref(), Some("1"));
        assert_eq!(dp1_1.output, "DP-1");
        // sway `visible` → the per-output active flag; `focused` → the one
        // global flag; `urgent` rides along.
        assert!(dp1_1.is_active && dp1_1.is_focused && !dp1_1.is_urgent);
        assert_eq!(dp1_1.active_window_id, Some(7));
        // The hidden workspace has no focus stack → no active window.
        assert!(!chips[1].is_active && !chips[1].is_focused);
        assert_eq!(chips[1].active_window_id, None);
        // The second output's visible workspace is per-output active with
        // its own focus head, urgent without being globally focused.
        assert!(chips[2].is_active && !chips[2].is_focused && chips[2].is_urgent);
        assert_eq!(chips[2].active_window_id, Some(12));

        let Some(niri::NiriEvent::WindowsChanged(windows)) = events.get(1).cloned() else {
            panic!("second event is WindowsChanged");
        };
        assert_eq!(windows.len(), 4);
        let brave = windows.iter().find(|w| w.id == 6).expect("tiled wayland leaf");
        assert_eq!(brave.app_id.as_deref(), Some("brave-browser"));
        assert_eq!(brave.workspace_id, Some(4));
        assert_eq!(brave.layout.as_ref().and_then(|l| l.tile_size), Some((960.0, 1024.0)));
        let focused = windows.iter().find(|w| w.id == 7).expect("focused leaf");
        assert!(focused.is_focused);
        // The floating window carries NO layout: it can never trigger the
        // full-width auto-hide rule.
        let floating = windows.iter().find(|w| w.id == 14).expect("floating leaf");
        assert_eq!(floating.layout, None);
        // XWayland: app_id is null on the wire, the class is the fallback.
        let x11 = windows.iter().find(|w| w.id == 12).expect("xwayland leaf");
        assert_eq!(x11.app_id.as_deref(), Some("st-256color"));
        assert_eq!(x11.workspace_id, Some(10));
        // The dockarea (swaybar) never became a window.
        assert!(windows.iter().all(|w| w.id != 5));
        let _ = (tree, ws_of_node);
    }

    #[test]
    fn workspace_focus_re_derives_and_urgent_patches_in_place() {
        let path = fake_socket_path("ws-events");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // Verifier #2: the re-derivation rides conn 1.
                FakeOp::OnConn(1),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
            ],
        );
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        let mut state = SwayState::default();
        let _ = state.derive(&mut ipc).expect("initial derive");

        // Urgency is fully carried by the event: NO round trips.
        let urgent = serde_json::from_str::<serde_json::Value>(EVENT_WORKSPACE_URGENT).unwrap();
        let events = state
            .on_ipc_event(&path, EVENT_WORKSPACE, &urgent)
            .expect("urgent event");
        assert_eq!(
            events,
            Some(vec![niri::NiriEvent::WorkspaceUrgencyChanged {
                id: 10,
                urgent: true
            }])
        );

        // A focus switch re-derives (GET_WORKSPACES then GET_TREE) so the
        // per-output active flags and the auto-hide rects stay fresh.
        let focus = serde_json::from_str::<serde_json::Value>(EVENT_WORKSPACE_FOCUS).unwrap();
        // Verifier #2: the derivation opens its own fresh query
        // connection — observable via the fake's OnConn scripting.
        let events = state
            .on_ipc_event(&path, EVENT_WORKSPACE, &focus)
            .expect("focus event");
        let events = events.expect("focus is not shutdown");
        assert_eq!(events.len(), 3);
        assert!(matches!(events[0], niri::NiriEvent::WorkspacesChanged(_)));
        assert!(matches!(events[1], niri::NiriEvent::WindowsChanged(_)));
        assert!(matches!(events[2], niri::NiriEvent::WindowFocusChanged(Some(7))));
        let _ = server.join().unwrap();
    }

    #[test]
    fn window_title_patches_without_round_trips() {
        let path = fake_socket_path("title");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
            ],
        );
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        let mut state = SwayState::default();
        let _ = state.derive(&mut ipc).expect("initial derive");

        let title = serde_json::from_str::<serde_json::Value>(EVENT_WINDOW_TITLE).unwrap();
        let events = state
            .on_ipc_event(&path, EVENT_WINDOW, &title)
            .expect("title event")
            .expect("title is not shutdown");
        assert_eq!(events.len(), 1);
        let Some(niri::NiriEvent::WindowOpenedOrChanged(win)) = events.first().cloned() else {
            panic!("title maps to WindowOpenedOrChanged");
        };
        assert_eq!(win.id, 6);
        assert_eq!(win.title.as_deref(), Some("Nuevo título — Brave"));
        assert_eq!(win.workspace_id, Some(4));
        // Title changes carry no geometry: no round trips were fired.
        let _ = server.join().unwrap();
    }

    #[test]
    fn window_close_clears_and_re_derives_surviving_geometry() {
        let path = fake_socket_path("close");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // The close's re-derivation rides conn 1 (verifier #4).
                FakeOp::OnConn(1),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // The unknown-title fallback derive rides conn 2.
                FakeOp::OnConn(2),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
            ],
        );
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        let mut state = SwayState::default();
        let _ = state.derive(&mut ipc).expect("initial derive");

        let close = serde_json::from_str::<serde_json::Value>(EVENT_WINDOW_CLOSE).unwrap();
        // Verifier #4: a close re-derives on its own query connection.
        let events = state
            .on_ipc_event(&path, EVENT_WINDOW, &close)
            .expect("close event")
            .expect("close is not shutdown");
        // Verifier #4: the removal FIRST (island/popout cleanup rides
        // the existing WindowClosed path), then a full re-derivation so
        // the surviving tiled windows' rects are fresh for auto-hide.
        assert_eq!(events.len(), 4);
        assert_eq!(events[0], niri::NiriEvent::WindowClosed { id: 14 });
        assert!(matches!(events[1], niri::NiriEvent::WorkspacesChanged(_)));
        assert!(matches!(events[2], niri::NiriEvent::WindowsChanged(_)));
        assert!(matches!(events[3], niri::NiriEvent::WindowFocusChanged(_)));

        // A title event for an id NO derivation ever saw: the recovery
        // valve re-derives instead of patching blind. (The fixture tree
        // still lists id 14, so the close's own re-derivation re-knows
        // it — the fallback retargets a genuinely foreign container.)
        // The fallback derive rides a third connection.
        let mut title = serde_json::from_str::<serde_json::Value>(EVENT_WINDOW_TITLE).unwrap();
        title["container"]["id"] = serde_json::json!(777);
        let events = state
            .on_ipc_event(&path, EVENT_WINDOW, &title)
            .expect("title after close")
            .expect("not shutdown");
        assert_eq!(events.len(), 3);
        let _ = server.join().unwrap();
    }

    #[test]
    fn unknown_events_are_ignored_and_shutdown_ends_the_stream() {
        let path = fake_socket_path("unknown");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
            ],
        );
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        let mut state = SwayState::default();
        let _ = state.derive(&mut ipc).expect("initial derive");
        let tick = serde_json::from_str::<serde_json::Value>(EVENT_TICK_EVENT).unwrap();
        assert_eq!(state.on_ipc_event(&path, EVENT_TICK, &tick).expect("tick"), Some(vec![]));
        let shutdown = serde_json::from_str::<serde_json::Value>(EVENT_SHUTDOWN_EXIT).unwrap();
        // None = the compositor is going away: the stream must stop, not
        // reconnect.
        assert_eq!(
            state.on_ipc_event(&path, EVENT_SHUTDOWN, &shutdown).expect("shutdown"),
            None
        );
        let _ = server.join().unwrap();
    }

    #[test]
    fn run_stream_snapshots_then_maps_live_events_until_shutdown() {
        let path = fake_socket_path("stream");
        let server = spawn_fake(
            &path,
            vec![
                // Conn 0: the SUBSCRIBED event socket.
                FakeOp::Reply(SUBSCRIBE, r#"{"success": true}"#),
                // Conn 1: the snapshot queries (verifier #2: never on
                // the subscribed socket).
                FakeOp::OnConn(1),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // A live workspace focus on the events socket drives a
                // re-derivation on a fresh query connection (conn 2).
                FakeOp::OnConn(0),
                FakeOp::Push(EVENT_WORKSPACE, EVENT_WORKSPACE_FOCUS),
                FakeOp::OnConn(2),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // A title patch: no round trips.
                FakeOp::OnConn(0),
                FakeOp::Push(EVENT_WINDOW, EVENT_WINDOW_TITLE),
                FakeOp::OnConn(0),
                FakeOp::Push(EVENT_SHUTDOWN, EVENT_SHUTDOWN_EXIT),
            ],
        );
        let mut out: Vec<StreamOut> = Vec::new();
        run_stream(&path, &mut |item| out.push(item));
        let received = server.join().unwrap();

        // Verifier #2: the subscribed connection carried ONLY the
        // subscribe handshake — no query ever rode it.
        assert_eq!(received[0], (0, SUBSCRIBE, r#"["workspace","window","output","shutdown"]"#.to_string()));
        assert!(
            received.iter().all(|(conn, rtype, _)| *conn != 0 || *rtype == SUBSCRIBE),
            "queries leaked onto the subscribed socket: {received:?}"
        );
        assert_eq!(received.len(), 5);

        // 3 snapshot + 3 re-derive + 1 title patch, then Ended.
        let events: Vec<&niri::NiriEvent> = out
            .iter()
            .filter_map(|item| match item {
                StreamOut::Event(e) => Some(e),
                StreamOut::Ended => None,
            })
            .collect();
        assert_eq!(events.len(), 7);
        assert!(matches!(events[0], niri::NiriEvent::WorkspacesChanged(_)));
        assert!(matches!(events[6], niri::NiriEvent::WindowOpenedOrChanged(_)));
        assert_eq!(out.last(), Some(&StreamOut::Ended));
    }

    #[test]
    fn run_stream_reconnects_and_re_snapshots_after_a_lost_stream() {
        let path = fake_socket_path("reconnect");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::OnConn(0),
                FakeOp::Reply(SUBSCRIBE, r#"{"success": true}"#),
                FakeOp::OnConn(1),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // The events socket dies mid-session.
                FakeOp::OnConn(0),
                FakeOp::Close,
                // The reconnect: a fresh subscribe + a fresh snapshot, so
                // a restarted compositor heals the bar's state.
                FakeOp::OnConn(0),
                FakeOp::Reply(SUBSCRIBE, r#"{"success": true}"#),
                FakeOp::OnConn(2),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                FakeOp::OnConn(0),
                FakeOp::Push(EVENT_SHUTDOWN, EVENT_SHUTDOWN_EXIT),
            ],
        );
        let mut out: Vec<StreamOut> = Vec::new();
        run_stream(&path, &mut |item| out.push(item));
        let received = server.join().unwrap();
        // Two sessions, each with its own SUBSCRIBE + snapshot pair
        // (events are pushes and record no request).
        assert_eq!(received.len(), 6);
        assert_eq!(received[0], (0, SUBSCRIBE, r#"["workspace","window","output","shutdown"]"#.to_string()));
        assert_eq!(received[3].1, SUBSCRIBE);
        // The second snapshot's events were applied after the loss.
        assert!(matches!(out[3], StreamOut::Event(niri::NiriEvent::WorkspacesChanged(_))));
        assert!(matches!(out[5], StreamOut::Event(niri::NiriEvent::WindowFocusChanged(_))));
        assert_eq!(out.last(), Some(&StreamOut::Ended));
    }

    #[test]
    fn run_stream_survives_a_quiet_gap_after_a_mid_session_round_trip() {
        // An idle desktop is the NORMAL state: after any mid-session
        // re-derivation (whose round trip re-arms a bounded reply
        // timeout), the event direction must go back to a blocking read
        // — otherwise every quiet gap over IPC_TIMEOUT looks like a lost
        // stream and the bar reconnect-storms forever.
        let path = fake_socket_path("quiet-gap");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::OnConn(0),
                FakeOp::Reply(SUBSCRIBE, r#"{"success": true}"#),
                FakeOp::OnConn(1),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // One event that forces a re-derivation (two round
                // trips, each re-arming the reply timeout).
                FakeOp::OnConn(0),
                FakeOp::Push(EVENT_WORKSPACE, EVENT_WORKSPACE_FOCUS),
                FakeOp::OnConn(2),
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS),
                // Then a quiet gap LONGER than the reply timeout, and
                // only then the next event. A client still reading with
                // the 2s timeout is already gone when this lands.
                FakeOp::OnConn(0),
                FakeOp::Gap(Duration::from_millis(2300)),
                FakeOp::Push(EVENT_WINDOW, EVENT_WINDOW_TITLE),
                FakeOp::OnConn(0),
                FakeOp::Push(EVENT_SHUTDOWN, EVENT_SHUTDOWN_EXIT),
            ],
        );
        let mut out: Vec<StreamOut> = Vec::new();
        run_stream(&path, &mut |item| out.push(item));
        server.join().unwrap();
        // The post-gap title event arrived as an event, not a reconnect.
        assert!(out.iter().any(|item| matches!(
            item,
            StreamOut::Event(niri::NiriEvent::WindowOpenedOrChanged(_))
        )));
        assert_eq!(out.last(), Some(&StreamOut::Ended));
        // Exactly ONE session: no "lost; reconnecting" cycle happened —
        // one snapshot triple + the re-derive triple + the title patch.
        assert_eq!(
            out.iter()
                .filter(|item| matches!(item, StreamOut::Event(niri::NiriEvent::WorkspacesChanged(_))))
                .count(),
            2
        );
        assert_eq!(out.iter().filter(|e| **e == StreamOut::Ended).count(), 1);
    }

    #[test]
    fn snapshot_events_bounded_times_out_on_a_wedged_server() {
        // Verifier defect 1: the server accepts and then goes silent —
        // the bounded wrapper must return within its OVERALL deadline
        // (the per-op 2s reply timeouts never get a chance to fire), so
        // focus recovery can never stall the UI thread.
        let path = fake_socket_path("wedged");
        // The server accepts (the listen backlog does that) and then
        // stays silent well past the deadline: only an overall deadline
        // can save the caller — the per-op 2s reply timeout fires too
        // late to count.
        let server = spawn_fake(&path, vec![FakeOp::Gap(Duration::from_millis(2500))]);
        let started = Instant::now();
        let result = snapshot_events_bounded(&path, Duration::from_millis(400));
        let elapsed = started.elapsed();
        server.join().unwrap();
        assert!(result.is_err(), "a wedged server must hit the deadline");
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
    }

    #[test]
    fn snapshot_events_bounded_never_blocks_on_a_wedged_listener() {
        // Verifier defect 1: connect itself had NO timeout — a listener
        // whose backlog is full blocks a std connect FOREVER. The bounded
        // wrapper must return within its deadline regardless.
        let path = fake_socket_path("wedged-listener");
        let _listener = UnixListener::bind(&path).expect("bind wedged listener");
        // Fill the listen backlog (std uses 128) and never accept.
        let mut sink = Vec::new();
        for _ in 0..200 {
            if let Ok(s) = UnixStream::connect(&path) {
                sink.push(s);
            } else {
                break;
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = snapshot_events_bounded(&path, Duration::from_millis(400));
            let _ = tx.send(result.is_err());
        });
        let failed = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("snapshot_events_bounded blocked past the guard deadline");
        assert!(failed, "the wedged listener must produce a bounded error");
    }

    #[test]
    fn snapshot_events_bounded_degrades_promptly_on_an_absent_socket() {
        // Verifier defect 1: a connect that can never succeed is bounded
        // too — no unbounded blocking connect on the caller's thread.
        let path = fake_socket_path("absent-bounded");
        let started = Instant::now();
        let result = snapshot_events_bounded(&path, Duration::from_secs(2));
        let elapsed = started.elapsed();
        assert!(result.is_err());
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
    }

    #[test]
    fn a_reply_of_the_wrong_type_is_a_protocol_error() {
        // Verifier defect 2: roundtrip validated only the payload, so a
        // frame slipped in ahead of the reply decoded as the answer. The
        // reply TYPE must match the request.
        let path = fake_socket_path("wrong-type");
        let server = spawn_fake(&path, vec![FakeOp::Reply(SUBSCRIBE, WORKSPACES_TWO_OUTPUTS)]);
        let mut ipc = SwayIpc::connect(&path).expect("connect fake sway");
        assert!(matches!(
            ipc.roundtrip(GET_WORKSPACES, b""),
            Err(SwayError::Protocol(_))
        ));
        server.join().unwrap();
    }

    #[test]
    fn named_workspaces_match_by_stable_id_across_outputs() {
        // Verifier defect 3: every named workspace carries num = -1, so
        // number-based matching aliased every named workspace with the
        // first one found — windows on "mail" inherited "chat"'s chip id
        // even across outputs. The stable sway id is the key.
        let tree: SwayNode = serde_json::from_str(r#"{"id":1,"name":"root","type":"root","nodes":[
            {"id":2,"name":"DP-1","type":"output","nodes":[
                {"id":99,"num":-1,"name":"chat","type":"workspace","focus":[10],"nodes":[
                    {"id":10,"name":"Chat","type":"con","app_id":"discord","focused":true,"rect":{"x":0,"y":0,"width":800,"height":600},"nodes":[],"floating_nodes":[],"focus":[]}
                ],"floating_nodes":[]}
            ],"floating_nodes":[]},
            {"id":3,"name":"HDMI-A-1","type":"output","nodes":[
                {"id":88,"num":-1,"name":"mail","type":"workspace","focus":[11],"nodes":[
                    {"id":11,"name":"Mail","type":"con","app_id":"thunderbird","rect":{"x":0,"y":0,"width":800,"height":600},"nodes":[],"floating_nodes":[],"focus":[]}
                ],"floating_nodes":[]}
            ],"floating_nodes":[]}
        ],"floating_nodes":[]}"#).unwrap();
        let raw: Vec<SwayWorkspace> = serde_json::from_str(r#"[
            {"id":99,"num":-1,"name":"chat","output":"DP-1","visible":true,"focused":true},
            {"id":88,"num":-1,"name":"mail","output":"HDMI-A-1","visible":true}
        ]"#).unwrap();
        let chips = convert_workspaces(&raw, &tree);
        // Each named workspace resolves ITS OWN focus head.
        assert_eq!(chips[0].active_window_id, Some(10));
        assert_eq!(chips[1].active_window_id, Some(11));
        // Windows inherit the chip id of THEIR workspace, not the first
        // num=-1 entry in the reply.
        let windows = convert_tree_windows(&tree, &workspace_node_map(&raw, &tree));
        assert_eq!(
            windows.iter().find(|w| w.id == 10).unwrap().workspace_id,
            Some(99)
        );
        assert_eq!(
            windows.iter().find(|w| w.id == 11).unwrap().workspace_id,
            Some(88)
        );
    }

    #[test]
    fn duplicate_numbers_focus_by_their_quoted_name() {
        // Verifier S2 #2: sway lets outputs share a workspace NUMBER under
        // different names ("1:web" and "1:mail" both carry num = 1), so
        // both registry entries resolved to `workspace number 1` — one
        // chip focused the other's workspace. A number shared by more
        // than one live workspace is ambiguous: every sharer keys on its
        // quoted full name instead (an exact match is unambiguous), while
        // unique numbers keep the positional-free number command.
        let raw: Vec<SwayWorkspace> = serde_json::from_str(
            r#"[
            {"id":990,"num":1,"name":"1:web","output":"DP-1","visible":true,"focused":true},
            {"id":991,"num":1,"name":"1:mail","output":"HDMI-A-1","visible":true},
            {"id":992,"num":2,"name":"2","output":"DP-1","visible":false}
        ]"#,
        )
        .unwrap();
        record_workspace_keys(&raw);
        assert_eq!(
            workspace_key(990),
            Some(SwayWsKey::Name("1:web".into())),
            "a shared number never targets number 1"
        );
        assert_eq!(workspace_key(991), Some(SwayWsKey::Name("1:mail".into())));
        assert_eq!(
            workspace_key(992),
            Some(SwayWsKey::Number(2)),
            "a unique number keeps the positional-free command"
        );
    }

    #[test]
    fn workspace_focus_commands_stay_positional_free_and_quoted() {
        // The command the focus worker sends: numbers positional-free,
        // names i3-quoted (workspace names are user data).
        assert_eq!(
            sway_workspace_focus_command(&SwayWsKey::Number(3)),
            "workspace --no-auto-back-and-forth number 3"
        );
        assert_eq!(
            sway_workspace_focus_command(&SwayWsKey::Name("1:mail".into())),
            "workspace --no-auto-back-and-forth \"1:mail\""
        );
        assert_eq!(
            sway_workspace_focus_command(&SwayWsKey::Name("we\"ird\\path".into())),
            "workspace --no-auto-back-and-forth \"we\\\"ird\\\\path\"",
            "quotes and backslashes escape inside the quoted name"
        );
    }

    #[test]
    fn subscribe_snapshot_then_drop_cycles_stay_bounded() {
        // Verifier S2 #3 (L8): a server that completes subscribe +
        // snapshot and THEN closes reset the failure budget every cycle —
        // reconnecting forever. The budget resets only after a session
        // SURVIVED a minimum time; an immediately-closed session counts
        // against it, so the loop ends in bounded degradation exactly
        // like the never-established case.
        let path = fake_socket_path("establish-drop");
        let ok = r#"{"success": true}"#;
        // Six full cycles of subscribe + snapshot + immediate close. With
        // the fix only RECONNECT_ATTEMPTS (3) of them can run before the
        // loop gives up — 9 exchanges, never all 18.
        let mut ops = Vec::new();
        for _ in 0..6 {
            ops.push(FakeOp::OnConn(0));
            ops.push(FakeOp::Reply(SUBSCRIBE, ok));
            ops.push(FakeOp::OnConn(1));
            ops.push(FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS));
            ops.push(FakeOp::Reply(GET_TREE, TREE_TWO_OUTPUTS));
            ops.push(FakeOp::OnConn(0));
            ops.push(FakeOp::Close);
            ops.push(FakeOp::OnConn(1));
            ops.push(FakeOp::Close);
        }
        let server = spawn_fake(&path, ops);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            run_stream(&path, &mut |item| {
                let _ = tx.send(item);
            });
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ended = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(StreamOut::Ended) => {
                    ended = true;
                    break;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let received = server.join().unwrap();
        assert!(ended, "run_stream never ended: the established-drop cycle retried forever");
        assert!(
            received.len() <= 9,
            "the budget must not reset on an immediately-closed session: {} exchanges",
            received.len()
        );
    }

    #[test]
    fn accept_then_drop_cycles_end_in_bounded_degradation() {
        // Verifier defect 5: the retry budget reset right after CONNECT,
        // so a server that accepts and then drops (or rejects the
        // snapshot) retried FOREVER. Only a session that got through
        // subscribe + snapshot may reset the budget.
        let path = fake_socket_path("accept-drop");
        let ok = r#"{"success": true}"#;
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(SUBSCRIBE, ok),
                FakeOp::Close,
                FakeOp::Reply(SUBSCRIBE, ok),
                FakeOp::Close,
                FakeOp::Reply(SUBSCRIBE, ok),
                FakeOp::Close,
            ],
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            run_stream(&path, &mut |item| {
                let _ = tx.send(item);
            });
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut ended = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(StreamOut::Ended) => {
                    ended = true;
                    break;
                }
                Ok(_) => {}
                // Cycles sleep 500ms apart: a quiet second is expected —
                // only the worker DISAPPEARING ends the wait.
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let received = server.join().unwrap();
        assert!(
            ended,
            "run_stream never ended: the accept-drop cycle retried forever"
        );
        // The bound is the ENDING itself: however the ops interleave with
        // the pending connects, only RECONNECT_ATTEMPTS cycles can run.
        assert!(received.len() <= 6, "unbounded exchanges: {received:?}");
    }

    #[test]
    fn a_wayland_client_without_app_id_keeps_its_title() {
        // Advisory: some Wayland clients never set app_id (and some
        // XWayland clients lack window_properties). They are real
        // windows: the model keeps them — title, focus and tile rect —
        // instead of dropping them from the tree.
        let tree: SwayNode = serde_json::from_str(r#"{"id":1,"name":"root","type":"root","nodes":[
            {"id":2,"name":"DP-1","type":"output","nodes":[
                {"id":3,"num":1,"name":"1","type":"workspace","focus":[4],"nodes":[
                    {"id":4,"name":"Minecraft","type":"con","app_id":null,"pid":4242,"shell":"xdg_shell","focused":true,"rect":{"x":0,"y":0,"width":1920,"height":1040},"nodes":[],"floating_nodes":[],"focus":[]}
                ],"floating_nodes":[]}
            ],"floating_nodes":[]}
        ],"floating_nodes":[]}"#).unwrap();
        let raw: Vec<SwayWorkspace> = serde_json::from_str(
            r#"[{"id":3,"num":1,"name":"1","output":"DP-1","visible":true,"focused":true}]"#,
        )
        .unwrap();
        let chips = convert_workspaces(&raw, &tree);
        assert_eq!(chips[0].active_window_id, Some(4));
        let windows = convert_tree_windows(&tree, &workspace_node_map(&raw, &tree));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].title.as_deref(), Some("Minecraft"));
        assert!(windows[0].is_focused);
        assert_eq!(
            windows[0].layout.as_ref().and_then(|l| l.tile_size),
            Some((1920.0, 1040.0))
        );
        assert_eq!(focused_window_id(&tree), Some(4));
    }

    #[test]
    fn run_stream_gives_up_when_the_socket_is_never_there() {
        let path = fake_socket_path("absent");
        let mut out: Vec<StreamOut> = Vec::new();
        run_stream(&path, &mut |item| out.push(item));
        // Degraded, not dead: one Ended, and the caller decides to keep
        // running (this must return, not exit the test process).
        assert_eq!(out, vec![StreamOut::Ended]);
    }

    #[test]
    fn sway_send_requires_every_reply_success() {
        let path = fake_socket_path("send-ok");
        let server = spawn_fake(
            &path,
            vec![FakeOp::Reply(
                RUN_COMMAND,
                r#"[{"success": true}, {"success": true}]"#,
            )],
        );
        assert!(sway_send(&path, "workspace number 2"));
        assert_eq!(
            server.join().unwrap(),
            vec![(0, RUN_COMMAND, "workspace number 2".to_string())]
        );

        let path = fake_socket_path("send-fail");
        let server = spawn_fake(
            &path,
            vec![FakeOp::Reply(
                RUN_COMMAND,
                r#"[{"success": true}, {"success": false, "error": "Invalid workspace"}]"#,
            )],
        );
        assert!(!sway_send(&path, "workspace number 99"));
        server.join().unwrap();

        // An unreachable socket is a plain false — the worker logs, the
        // shell keeps running.
        assert!(!sway_send(&fake_socket_path("absent-send"), "exit"));
    }

    #[test]
    fn focus_commands_map_ids_numbers_names_and_placeholders() {
        // The registry is populated exactly like a derivation fills it:
        // numbered workspaces focus by number, named ones by quoted name.
        let raw: Vec<SwayWorkspace> = serde_json::from_str(
            r#"[
                {"id":4,"num":1,"name":"1","output":"DP-1"},
                {"id":21,"num":-1,"name":"chat","output":"DP-1"}
            ]"#,
        )
        .unwrap();
        let _chips = vec![
            niri::Workspace {
                id: 4,
                idx: 1,
                name: Some("1".into()),
                output: "DP-1".into(),
                is_urgent: false,
                is_active: true,
                is_focused: true,
                active_window_id: None,
            },
            niri::Workspace {
                id: 21,
                idx: 2,
                name: Some("chat".into()),
                output: "DP-1".into(),
                is_urgent: false,
                is_active: false,
                is_focused: false,
                active_window_id: None,
            },
        ];
        record_workspace_keys(&raw);
        assert_eq!(workspace_key(4), Some(SwayWsKey::Number(1)));
        assert_eq!(workspace_key(21), Some(SwayWsKey::Name("chat".into())));

        let path = fake_socket_path("focus-number");
        let server = spawn_fake(&path, vec![FakeOp::Reply(RUN_COMMAND, r#"[{"success": true}]"#)]);
        assert!(focus_workspace_by_id(&path, 4));
        // Advisory: --no-auto-back-and-forth — clicking the ACTIVE
        // workspace must stay put, never bounce to the previous one.
        assert_eq!(
            server.join().unwrap(),
            vec![(0, RUN_COMMAND, "workspace --no-auto-back-and-forth number 1".to_string())]
        );

        let path = fake_socket_path("focus-name");
        let server = spawn_fake(&path, vec![FakeOp::Reply(RUN_COMMAND, r#"[{"success": true}]"#)]);
        assert!(focus_workspace_by_id(&path, 21));
        assert_eq!(
            server.join().unwrap(),
            vec![(0, RUN_COMMAND, "workspace --no-auto-back-and-forth \"chat\"".to_string())]
        );

        // An id the stream never saw: a log + false, never a bogus command.
        let path = fake_socket_path("focus-unknown");
        let server = spawn_fake(&path, vec![]);
        assert!(!focus_workspace_by_id(&path, 777));
        server.join().unwrap();

        // The placeholder pad targeting (verifier #6): pad numbers are
        // output-LOCAL ordinals but sway numbers are GLOBAL — the pad
        // queries the live numbers and targets the smallest number free
        // GLOBALLY (≥ the pad ordinal), so after `focus output` the
        // workspace is created on THAT output, never an existing
        // workspace on another one.
        let path = fake_socket_path("focus-placeholder");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(RUN_COMMAND, r#"[{"success": true}, {"success": true}]"#),
            ],
        );
        // Pad ordinal 2 on DP-1: numbers 1, 2, 3 are all taken globally →
        // the smallest free number ≥ 2 is 4, created on the focused output.
        assert!(focus_placeholder(&path, "DP-1", 2));
        assert_eq!(
            server.join().unwrap(),
            vec![
                (0, GET_WORKSPACES, "".to_string()),
                (
                    0,
                    RUN_COMMAND,
                    "focus output \"DP-1\"; workspace --no-auto-back-and-forth number 4".to_string()
                ),
            ]
        );

        // Pad ordinal 1 with 1 taken: still skips to the free number.
        let path = fake_socket_path("focus-placeholder-1");
        let server = spawn_fake(
            &path,
            vec![
                FakeOp::Reply(GET_WORKSPACES, WORKSPACES_TWO_OUTPUTS),
                FakeOp::Reply(RUN_COMMAND, r#"[{"success": true}, {"success": true}]"#),
            ],
        );
        assert!(focus_placeholder(&path, "HDMI-A-1", 1));
        assert_eq!(
            server.join().unwrap()[1],
            (
                0,
                RUN_COMMAND,
                "focus output \"HDMI-A-1\"; workspace --no-auto-back-and-forth number 4".to_string()
            )
        );
    }

    #[test]
    fn free_workspace_number_skips_globally_used_numbers() {
        // Verifier #6: the pad must land on a number NO output uses, or
        // `workspace number N` would jump to another output's workspace.
        let used = |nums: &[i32]| -> Vec<SwayWorkspace> {
            nums.iter()
                .enumerate()
                .map(|(i, num)| SwayWorkspace {
                    id: Some(i as u64),
                    num: *num,
                    name: Some(num.to_string()),
                    output: Some("DP-1".into()),
                    focused: false,
                    visible: false,
                    urgent: false,
                })
                .collect()
        };
        assert_eq!(free_workspace_number(&used(&[1, 2, 3]), 2), Some(4));
        assert_eq!(free_workspace_number(&used(&[1, 3]), 2), Some(2));
        assert_eq!(free_workspace_number(&used(&[]), 1), Some(1));
        // Named workspaces (num -1) occupy no number.
        assert_eq!(free_workspace_number(&used(&[-1]), 1), Some(1));
    }

    #[test]
    fn quote_i3_escapes_quotes_and_backslashes() {
        assert_eq!(quote_i3("chat"), "\"chat\"");
        assert_eq!(quote_i3(r#"we "b" \ x"#), "\"we \\\"b\\\" \\\\ x\"");
    }

    #[test]
    fn socket_path_honors_swaysock_only() {
        // SWAYSOCK set → sway, even with NIRI_SOCKET also set.
        unsafe { std::env::set_var("SWAYSOCK", "/oh-shell-test/fake.sock") };
        unsafe { std::env::set_var("NIRI_SOCKET", "/oh-shell-test/niri.sock") };
        assert_eq!(socket_path().as_deref(), Some("/oh-shell-test/fake.sock"));
        // SWAYSOCK unset → None: the niri backend takes over, never sway.
        unsafe { std::env::remove_var("SWAYSOCK") };
        assert_eq!(socket_path(), None);
        unsafe { std::env::remove_var("NIRI_SOCKET") };
    }

    #[test]
    fn unnamed_workspaces_keep_a_usable_index_and_stable_ids() {
        let tree = SwayNode::default();
        let raw: Vec<SwayWorkspace> = serde_json::from_str(
            r#"[
                {"id":31,"num":-1,"name":"web","output":"DP-1","visible":true},
                {"id":32,"num":-1,"name":"docs","output":"DP-1","visible":false}
            ]"#,
        )
        .unwrap();
        let chips = convert_workspaces(&raw, &tree);
        // num is -1: the per-output order is the index fallback.
        assert_eq!(chips[0].idx, 1);
        assert_eq!(chips[1].idx, 2);
        // Sway ids stay the stable identity the focus registry keys on.
        assert_eq!(chips[0].id, 31);
        assert_eq!(chips[1].id, 32);
    }
}
