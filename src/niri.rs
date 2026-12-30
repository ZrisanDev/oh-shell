//! Typed niri IPC events, read straight off the compositor socket
//! (`$NIRI_SOCKET`, F17 T20) — no `niri msg` child process.
//!
//! Push, never polled: each line is one single-key JSON object mapping an
//! event name to its payload. Parsing is deliberately loose — unknown event
//! names return `None` and unknown payload fields are ignored, so a
//! compositor update can never break the bar (F5 S1). The event types
//! mirrored here are exactly the ones the bar consumes; everything else
//! (layout details, focus timestamps, casts) stays out of the model.
//!
//! The transport below mirrors the sway backend's posture: bounded
//! connect, bounded handshake, push reads with no timeout once the
//! stream established, a bounded reconnect budget and — past it — one
//! log line and [`StreamOut::Ended`], never a process exit.

use serde::Deserialize;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// One niri workspace. `output` is what makes per-output state derivable
/// client-side: filter this list by output name to drive each bar.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Workspace {
    pub id: u64,
    pub idx: u64,
    pub name: Option<String>,
    pub output: String,
    #[serde(default)]
    pub is_urgent: bool,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default)]
    pub is_focused: bool,
    #[serde(default)]
    pub active_window_id: Option<u64>,
}

/// One niri window, trimmed to the fields the bar renders. Layout geometry
/// and focus timestamps are intentionally not modeled.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Window {
    pub id: u64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub workspace_id: Option<u64>,
    #[serde(default)]
    pub is_focused: bool,
    #[serde(default)]
    pub is_urgent: bool,
    /// Scrolling-layout geometry, trimmed to the tile size in workspace
    /// view coordinates — the input for the F6 auto-hide full-width rule.
    #[serde(default)]
    pub layout: Option<WindowLayout>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct WindowLayout {
    #[serde(default)]
    pub tile_size: Option<(f64, f64)>,
}

/// Keyboard layouts as configured in niri (consumed by a later task).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct KeyboardLayouts {
    pub names: Vec<String>,
    pub current_idx: usize,
}

/// One connected output, trimmed to the name that anchors a bar.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Output {
    pub name: String,
}

/// The typed subset of niri's event stream that the bar consumes.
#[derive(Debug, Clone, PartialEq)]
pub enum NiriEvent {
    WorkspacesChanged(Vec<Workspace>),
    WorkspaceUrgencyChanged { id: u64, urgent: bool },
    /// A workspace became the active one on its output (niri emits this
    /// on every workspace switch — there is no WorkspacesChanged then,
    /// so this is the only signal that updates the per-output active
    /// flags the auto-hide rule reads).
    WorkspaceActivated { id: u64, focused: bool },
    WorkspaceActiveWindowChanged {
        workspace_id: u64,
        active_window_id: Option<u64>,
    },
    WindowsChanged(Vec<Window>),
    /// A window opened or CHANGED (title, app_id, focus…). niri ≤25.x
    /// named it WindowOpenedOrUpdated; 26.04+ WindowOpenedOrChanged —
    /// both are parsed (title changes arrive ONLY through this event).
    WindowOpenedOrChanged(Window),
    WindowClosed { id: u64 },
    WindowFocusChanged(Option<u64>),
    /// Layout-only updates: [window_id, layout] pairs (fires on tile
    /// resizes — the auto-hide rule's real-time input).
    WindowLayoutsChanged(Vec<(u64, WindowLayout)>),
    KeyboardLayoutsChanged(KeyboardLayouts),
    FocusedOutputChanged(Option<String>),
    OutputsChanged(Vec<Output>),
}

/// One niri event payload: a struct mirrored from the protocol.
#[derive(Deserialize)]
struct WorkspacesChangedPayload {
    #[serde(default)]
    workspaces: Vec<Workspace>,
}

#[derive(Deserialize)]
struct WindowsChangedPayload {
    #[serde(default)]
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct WindowOpenedOrChangedPayload {
    #[serde(default)]
    window: Option<Window>,
}

#[derive(Deserialize)]
struct WindowLayoutsChangedPayload {
    #[serde(default)]
    changes: Vec<(u64, WindowLayout)>,
}

#[derive(Deserialize)]
struct IdPayload {
    #[serde(default)]
    id: Option<u64>,
}

#[derive(Deserialize)]
struct WorkspaceUrgencyChangedPayload {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    urgent: bool,
}

#[derive(Deserialize)]
struct WorkspaceActivatedPayload {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    focused: bool,
}

#[derive(Deserialize)]
struct WorkspaceActiveWindowChangedPayload {
    #[serde(default)]
    workspace_id: Option<u64>,
    #[serde(default)]
    active_window_id: Option<u64>,
}

#[derive(Deserialize)]
struct KeyboardLayoutsChangedPayload {
    #[serde(default)]
    keyboard_layouts: Option<KeyboardLayouts>,
}

#[derive(Deserialize)]
struct FocusedOutputChangedPayload {
    #[serde(default)]
    output: Option<String>,
}

#[derive(Deserialize)]
struct OutputsChangedPayload {
    #[serde(default)]
    outputs: Vec<Output>,
}

/// Parses one event-stream line into a typed event, or `None` when the line
/// is not JSON, has no key, or names an event the bar does not consume.
pub fn parse_event(line: &str) -> Option<NiriEvent> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    let (key, payload) = obj.into_iter().next()?;
    match key.as_str() {
        "WorkspacesChanged" => {
            let p: WorkspacesChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WorkspacesChanged(p.workspaces))
        }
        "WorkspaceUrgencyChanged" => {
            let p: WorkspaceUrgencyChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WorkspaceUrgencyChanged {
                id: p.id?,
                urgent: p.urgent,
            })
        }
        "WorkspaceActivated" => {
            let p: WorkspaceActivatedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WorkspaceActivated {
                id: p.id?,
                focused: p.focused,
            })
        }
        "WorkspaceActiveWindowChanged" => {
            let p: WorkspaceActiveWindowChangedPayload =
                serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WorkspaceActiveWindowChanged {
                workspace_id: p.workspace_id?,
                active_window_id: p.active_window_id,
            })
        }
        "WindowsChanged" => {
            let p: WindowsChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WindowsChanged(p.windows))
        }
        "WindowOpenedOrChanged" | "WindowOpenedOrUpdated" => {
            let p: WindowOpenedOrChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WindowOpenedOrChanged(p.window?))
        }
        "WindowClosed" => {
            let p: IdPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WindowClosed { id: p.id? })
        }
        "WindowLayoutsChanged" => {
            let p: WindowLayoutsChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WindowLayoutsChanged(p.changes))
        }
        "WindowFocusChanged" => {
            let p: IdPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::WindowFocusChanged(p.id))
        }
        "KeyboardLayoutsChanged" => {
            let p: KeyboardLayoutsChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::KeyboardLayoutsChanged(p.keyboard_layouts?))
        }
        "FocusedOutputChanged" => {
            let p: FocusedOutputChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::FocusedOutputChanged(p.output))
        }
        "OutputsChanged" => {
            let p: OutputsChangedPayload = serde_json::from_value(payload.clone()).ok()?;
            Some(NiriEvent::OutputsChanged(p.outputs))
        }
        _ => None,
    }
}

// --- F17 T20 (S25): the JSON IPC transport over $NIRI_SOCKET -------------
//
// Wire shapes captured on the installed niri 26.04 (v26.04-modified):
// every request is ONE newline-terminated JSON line and every reply is
// ONE newline-terminated JSON line. The unit `Request` variants serialize
// as bare JSON strings (`"EventStream"`, `"Workspaces"`, `"Windows"` —
// exactly the bytes the `niri msg` client sends), actions nest under
// `"Action"`, and every reply is the envelope `{"Ok":…}` or `{"Err":…}`:
// queries answer `{"Ok":{"Workspaces":[…]}}`, the event stream gates on
// `{"Ok":"Handled"}` and then pushes event lines forever.

/// Bound on every IPC op — the connect wait, the write and the read of
/// one reply each get at most this long, so a wedged compositor can
/// never stall its caller for longer.
pub const IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// The reconnect budget (the sway backend's posture): bounded attempts,
/// bounded delays, and the budget resets ONLY once a session established
/// AND survived — an accept-then-drop server must end in bounded
/// degradation, never a forever loop.
const RECONNECT_ATTEMPTS: u32 = 3;
const RECONNECT_DELAY: Duration = Duration::from_millis(500);
const SESSION_SURVIVAL_MIN: Duration = Duration::from_secs(5);

/// What the event-stream loop hands its caller: typed events while the
/// socket lives, then ONE [`StreamOut::Ended`] when the bounded reconnect
/// budget is exhausted — keep the last frame, the shell never exits.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamOut {
    Event(NiriEvent),
    Ended,
}

/// The niri socket path this shell talks to (`NIRI_SOCKET`, exactly the
/// variable the `niri` tools themselves honor). `None` when unset.
pub fn socket_path() -> Option<String> {
    std::env::var("NIRI_SOCKET")
        .ok()
        .filter(|path| !path.is_empty())
}

/// Bounded nonblocking connect: a listener with a full backlog can block
/// a plain `UnixStream::connect` FOREVER, and nothing compositor-bound
/// may stall the shell. The returned stream is blocking again, with
/// [`IPC_TIMEOUT`] read and write bounds.
pub fn connect_bounded(path: &str) -> Option<UnixStream> {
    let addr = rustix::net::SocketAddrUnix::new(path).ok()?;
    let fd = rustix::net::socket_with(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        rustix::net::SocketFlags::NONBLOCK | rustix::net::SocketFlags::CLOEXEC,
        None,
    )
    .ok()?;
    if let Err(error) = rustix::net::connect(&fd, &addr) {
        if error != rustix::io::Errno::INPROGRESS {
            return None;
        }
        let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::OUT)];
        let wait =
            rustix::event::Timespec { tv_sec: IPC_TIMEOUT.as_secs() as _, tv_nsec: 0 };
        if rustix::event::poll(&mut fds, Some(&wait)) != Ok(1)
            || rustix::net::sockopt::socket_error(&fd) != Ok(Ok(()))
        {
            return None;
        }
    }
    let stream = UnixStream::from(fd);
    if stream.set_nonblocking(false).is_err()
        || stream.set_read_timeout(Some(IPC_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IPC_TIMEOUT)).is_err()
    {
        return None;
    }
    Some(stream)
}

/// The event-stream request: exactly the bytes the `niri msg --json
/// event-stream` client sends — a bare JSON-string line (the externally
/// tagged serialization of niri's unit `EventStream` request variant).
pub fn event_stream_request() -> &'static str {
    "\"EventStream\""
}

/// The workspaces query line, exactly the bytes the `niri msg --json
/// workspaces` client sends.
pub fn workspaces_request() -> &'static str {
    "\"Workspaces\""
}

/// The windows query line, exactly the bytes the `niri msg --json
/// windows` client sends.
pub fn windows_request() -> &'static str {
    "\"Windows\""
}

/// The logout action, exactly the bytes the `niri msg action quit`
/// client sends (captured verbatim on 26.04: `Quit` is a struct variant
/// carrying `skip_confirmation`). Only ever sent by an explicit logout
/// press; the wire tests pin the shape read-only, against fakes.
pub fn quit_request() -> serde_json::Value {
    serde_json::json!({ "Action": { "Quit": { "skip_confirmation": false } } })
}

/// One JSON-IPC round trip on the socket at `path`: bounded connect, one
/// request line out, ONE reply line back (niri answers once the request
/// line is complete), parsed as JSON. `None` on any transport or parse
/// failure — the caller degrades, it never exits.
pub fn round_trip(path: &str, request: &str) -> Option<serde_json::Value> {
    let mut stream = connect_bounded(path)?;
    let mut line = request.to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).ok()?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).ok()?;
    serde_json::from_str(&reply).ok()
}

/// Whether one ended session's outcome resets the reconnect budget: only
/// a session that established AND survived the minimum does — a
/// short-lived success is a handshake with a broken server, and the
/// accept-gate-close cycle must end in bounded degradation.
fn resets_reconnect_budget(established: bool, survived: Duration) -> bool {
    established && survived >= SESSION_SURVIVAL_MIN
}

/// One event-stream session: bounded connect, the captured request line,
/// the Ok gate (`{"Ok":"Handled"}`), then push forever — the read
/// timeout is CLEARED once the gate passed, because an idle desktop is
/// normal and must never look lost. Unknown event names and garbage
/// lines are dropped by [`parse_event`], never fatal. Returns whether
/// the session got through the gate (the reconnect budget may only
/// reset after that).
fn stream_session(path: &str, out: &mut dyn FnMut(StreamOut)) -> bool {
    let Some(stream) = connect_bounded(path) else {
        return false;
    };
    // One reader for the whole connection: a dropped intermediate
    // BufReader would silently swallow event lines it had buffered
    // beyond the gate reply.
    let mut reader = BufReader::new(stream);
    let mut line = event_stream_request().to_string();
    line.push('\n');
    if reader.get_mut().write_all(line.as_bytes()).is_err() {
        return false;
    }
    let mut reply = String::new();
    if reader.read_line(&mut reply).is_err() {
        return false;
    }
    let gated = serde_json::from_str::<serde_json::Value>(&reply)
        .ok()
        .is_some_and(|value| value.get("Ok").is_some());
    if !gated {
        return false;
    }
    if reader.get_mut().set_read_timeout(None).is_err() {
        return true;
    }
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            // EOF (the compositor closed) or a transport error: the
            // session DID establish, so it counts for the budget reset.
            Ok(0) | Err(_) => return true,
            Ok(_) => {}
        }
        if let Some(event) = parse_event(line.trim_end_matches(['\n', '\r'])) {
            out(StreamOut::Event(event));
        }
    }
}

/// The long-running niri event stream: subscribe over the socket and map
/// live events, reconnecting on loss inside the bounded budget — never
/// a child process, never a process exit. Past the budget: one log line
/// and ONE [`StreamOut::Ended`]; the shell keeps its last frame.
pub fn run_stream(path: &str, out: &mut dyn FnMut(StreamOut)) {
    let mut failures = 0u32;
    loop {
        let started = Instant::now();
        let established = stream_session(path, out);
        if resets_reconnect_budget(established, started.elapsed()) {
            failures = 0;
        } else {
            failures += 1;
        }
        if failures >= RECONNECT_ATTEMPTS {
            eprintln!(
                "oh-shell: niri IPC unavailable at {path}; the bar keeps running without workspace updates"
            );
            out(StreamOut::Ended);
            return;
        }
        eprintln!("oh-shell: niri event stream lost; reconnecting");
        std::thread::sleep(RECONNECT_DELAY);
    }
}

/// One decoded query: the reply must carry `{"Ok":{<key>:…}}` (the
/// captured envelope) and the payload must parse into `T` — the typed
/// models' own loose parsing applies, so unknown fields never break it.
fn query<T: serde::de::DeserializeOwned>(
    path: &str,
    request: &str,
    key: &str,
) -> Result<T, String> {
    let reply =
        round_trip(path, request).ok_or_else(|| format!("{path}: niri IPC unreachable"))?;
    let payload = reply
        .get("Ok")
        .and_then(|ok| ok.get(key))
        .ok_or_else(|| format!("{path}: unexpected reply for {request}"))?;
    serde_json::from_value(payload.clone())
        .map_err(|e| format!("{path}: bad {key} payload: {e}"))
}

/// One snapshot's queries: Workspaces and Windows each ride their own
/// fresh query connection (never the event stream), then the caller
/// decides the shape (state pairs for startup, synthesized events for
/// focus recovery).
fn snapshot_state(path: &str) -> Result<(Vec<Workspace>, Vec<Window>), String> {
    let workspaces = query(path, workspaces_request(), "Workspaces")?;
    let windows = query(path, windows_request(), "Windows")?;
    Ok((workspaces, windows))
}

/// One snapshot with an OVERALL deadline (the sway posture): the queries
/// run on a short-lived worker (every connect and read is bounded too),
/// and the caller waits at most `overall` — a wedged compositor can
/// stall neither startup nor focus recovery. On deadline, one error;
/// the worker finishes on its own bounded schedule and its result is
/// dropped.
pub fn snapshot_state_bounded(
    path: &str,
    overall: Duration,
) -> Result<(Vec<Workspace>, Vec<Window>), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_path = path.to_string();
    std::thread::Builder::new()
        .name("niri-snapshot".into())
        .spawn(move || {
            let _ = tx.send(snapshot_state(&worker_path));
        })
        .map_err(|_| format!("{path}: snapshot worker failed to spawn"))?;
    match rx.recv_timeout(overall) {
        Ok(result) => result,
        Err(_) => Err(format!(
            "{path}: snapshot deadline exceeded; keeping the current model"
        )),
    }
}

/// One snapshot as synthesized typed events (the focus-recovery shape):
/// WorkspacesChanged + WindowsChanged + WindowFocusChanged, the window
/// niri marks focused being the focus authority — exactly what the real
/// event stream delivers first, so recovery applies through the ONE
/// event path.
pub fn snapshot_events_bounded(path: &str, overall: Duration) -> Result<Vec<NiriEvent>, String> {
    let (workspaces, windows) = snapshot_state_bounded(path, overall)?;
    let focused = windows.iter().find(|win| win.is_focused).map(|win| win.id);
    Ok(vec![
        NiriEvent::WorkspacesChanged(workspaces),
        NiriEvent::WindowsChanged(windows),
        NiriEvent::WindowFocusChanged(focused),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured verbatim from `niri msg --json event-stream` on niri
    // 26.04-modified (CachyOS), 2026-12-26, outputs DP-2 + HDMI-A-2.

    #[test]
    fn parses_captured_workspaces_changed() {
        let line = r#"{"WorkspacesChanged":{"workspaces":[{"id":1,"idx":1,"name":null,"output":"DP-2","is_urgent":false,"is_active":true,"is_focused":false,"active_window_id":8},{"id":4,"idx":2,"name":null,"output":"DP-2","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":null},{"id":5,"idx":2,"name":null,"output":"HDMI-A-2","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":null},{"id":2,"idx":1,"name":null,"output":"HDMI-A-2","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":2}]}}"#;
        let Some(NiriEvent::WorkspacesChanged(workspaces)) = parse_event(line) else {
            panic!("expected WorkspacesChanged");
        };
        assert_eq!(workspaces.len(), 4);
        assert_eq!(workspaces[0].id, 1);
        assert_eq!(workspaces[0].output, "DP-2");
        assert_eq!(workspaces[0].active_window_id, Some(8));
        // Focused workspace lives on the second output: per-output state is
        // derivable purely from this payload.
        let focused: Vec<&Workspace> = workspaces.iter().filter(|ws| ws.is_focused).collect();
        assert_eq!(focused.len(), 1);
        assert_eq!(focused[0].output, "HDMI-A-2");
        assert_eq!(focused[0].active_window_id, Some(2));
    }

    #[test]
    fn parses_captured_windows_changed() {
        // Verbatim shape; long titles truncated for brevity.
        let line = concat!(
            r#"{"WindowsChanged":{"windows":[{"id":8,"title":"Llegó sin camisa · En busca de la felicidad - YouTube - Brave Origin","#,
            r#""app_id":"brave-origin","pid":8066,"workspace_id":1,"is_focused":false,"is_floating":false,"is_urgent":false,"layout":{"pos_in_scrolling_layout":[1,1],"tile_size":[1680.0,1011.0],"window_size":[1680,1011],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[0.0,0.0]},"focus_timestamp":{"secs":9480,"nanos":367063897}},"#,
            r#"{"id":2,"title":"Gentle Shell","app_id":"dev.gentle-shell.gpui","pid":3719,"workspace_id":2,"is_focused":true,"is_floating":false,"is_urgent":false,"layout":{},"focus_timestamp":null}]}}"#,
        );
        let Some(NiriEvent::WindowsChanged(windows)) = parse_event(line) else {
            panic!("expected WindowsChanged");
        };
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].app_id.as_deref(), Some("brave-origin"));
        assert_eq!(windows[0].workspace_id, Some(1));
        assert!(windows[1].is_focused);
        assert_eq!(windows[1].pid, Some(3719));
        // tile_size drives the F6 auto-hide rule (full-width detection).
        assert_eq!(windows[0].layout.as_ref().and_then(|l| l.tile_size), Some((1680.0, 1011.0)));
    }

    #[test]
    fn parses_captured_keyboard_layouts_changed() {
        let line = r#"{"KeyboardLayoutsChanged":{"keyboard_layouts":{"names":["Spanish (Latin American)"],"current_idx":0}}}"#;
        let Some(NiriEvent::KeyboardLayoutsChanged(layouts)) = parse_event(line) else {
            panic!("expected KeyboardLayoutsChanged");
        };
        assert_eq!(layouts.names, vec!["Spanish (Latin American)"]);
        assert_eq!(layouts.current_idx, 0);
    }

    #[test]
    fn parses_focus_open_close_and_urgency_events() {
        assert_eq!(
            parse_event(r#"{"WindowFocusChanged":{"id":8}}"#),
            Some(NiriEvent::WindowFocusChanged(Some(8)))
        );
        // niri answers null when focus clears.
        assert_eq!(
            parse_event(r#"{"WindowFocusChanged":{"id":null}}"#),
            Some(NiriEvent::WindowFocusChanged(None))
        );
        assert_eq!(
            parse_event(r#"{"WindowClosed":{"id":42}}"#),
            Some(NiriEvent::WindowClosed { id: 42 })
        );
        assert_eq!(
            parse_event(r#"{"WorkspaceUrgencyChanged":{"id":1,"urgent":true}}"#),
            Some(NiriEvent::WorkspaceUrgencyChanged {
                id: 1,
                urgent: true
            })
        );
    }

    #[test]
    fn workspace_activated_parses_verbatim_sample() {
        // Captured verbatim from `niri msg --json event-stream` on niri
        // 26.04 when switching workspaces: this is the ONLY switch signal
        // (no WorkspacesChanged arrives) — dropping it left the auto-hide
        // rule reading stale per-output active flags (F7 bug report).
        assert_eq!(
            parse_event(r#"{"WorkspaceActivated":{"id":4,"focused":true}}"#),
            Some(NiriEvent::WorkspaceActivated { id: 4, focused: true })
        );
    }

    #[test]
    fn parses_window_opened_or_changed_both_names() {
        // niri 26.04 verbatim (live capture): the name changed from
        // WindowOpenedOrUpdated — title changes arrive ONLY through this
        // event, so the old name must keep parsing for older niris.
        let new_line = r#"{"WindowOpenedOrChanged":{"window":{"id":9,"title":"TITLE_B","app_id":"kitty","pid":7,"workspace_id":1,"is_focused":true,"is_floating":false,"is_urgent":false}}}"#;
        let Some(NiriEvent::WindowOpenedOrChanged(win)) = parse_event(new_line) else {
            panic!("expected WindowOpenedOrChanged");
        };
        assert_eq!(win.id, 9);
        assert_eq!(win.title.as_deref(), Some("TITLE_B"));

        let old_line = r#"{"WindowOpenedOrUpdated":{"window":{"id":9,"title":"nvim","app_id":"nvim","pid":100,"workspace_id":1,"is_focused":true,"is_floating":false,"is_urgent":false}}}"#;
        let Some(NiriEvent::WindowOpenedOrChanged(win)) = parse_event(old_line) else {
            panic!("expected WindowOpenedOrUpdated alias");
        };
        assert_eq!(win.app_id.as_deref(), Some("nvim"));
    }

    #[test]
    fn parses_outputs_changed_loosely() {
        // Output payload shape is wider than modeled; the name is all the
        // bar needs. Shape verified live in T5 (hotplug).
        let line = r#"{"OutputsChanged":{"outputs":[{"name":"DP-2"},{"name":"HDMI-A-2"}]}}"#;
        let Some(NiriEvent::OutputsChanged(outputs)) = parse_event(line) else {
            panic!("expected OutputsChanged");
        };
        assert_eq!(
            outputs.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(),
            vec!["DP-2", "HDMI-A-2"]
        );
    }

    #[test]
    fn parses_captured_window_layouts_changed() {
        // Captured verbatim during a maximize-column cycle on 26.04: layout
        // changes arrive as [window_id, layout] pairs, one event per tile
        // resize — the auto-hide rule's real-time input (F6 T5).
        let line = r#"{"WindowLayoutsChanged":{"changes":[[6,{"pos_in_scrolling_layout":[1,1],"tile_size":[822.0,1026.0],"window_size":[818,1022],"tile_pos_in_workspace_view":null,"window_offset_in_tile":[0.0,1.0]}]]}}"#;
        let Some(NiriEvent::WindowLayoutsChanged(changes)) = parse_event(line) else {
            panic!("expected WindowLayoutsChanged");
        };
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, 6);
        assert_eq!(changes[0].1.tile_size, Some((822.0, 1026.0)));
    }

    #[test]
    fn parses_captured_workspace_active_window_changed() {
        // Captured verbatim on a same-workspace focus switch: the workspace
        // list must track the active window or the auto-hide rule reads a
        // stale one (F6 T5).
        let line = r#"{"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":6}}"#;
        let Some(NiriEvent::WorkspaceActiveWindowChanged { workspace_id, active_window_id }) =
            parse_event(line)
        else {
            panic!("expected WorkspaceActiveWindowChanged");
        };
        assert_eq!(workspace_id, 1);
        assert_eq!(active_window_id, Some(6));
        // Null clears it (the workspace has no active window).
        let line = r#"{"WorkspaceActiveWindowChanged":{"workspace_id":2,"active_window_id":null}}"#;
        assert_eq!(
            parse_event(line),
            Some(NiriEvent::WorkspaceActiveWindowChanged {
                workspace_id: 2,
                active_window_id: None
            })
        );
    }

    // ------------------------------------------------------------------
    // F17 T20 (S25): the direct JSON IPC over $NIRI_SOCKET. The wire
    // shapes below were captured verbatim from the installed niri 26.04
    // (v26.04-modified): a fake-socket run of the `niri msg` client
    // recorded its exact request bytes, and a read-only probe of the
    // real session socket (queries + one EventStream subscribe, no
    // actions) recorded the reply shapes. The fake server here replays
    // those shapes; it never touches a real session socket.
    // ------------------------------------------------------------------

    /// One scripted connection the fake niri server makes: read one
    /// request line, record it, then answer per the variant.
    #[derive(Clone, Copy)]
    enum FakeConn {
        /// Answer one reply line, keep the connection open (a query that
        /// niri answers and closes).
        Reply(&'static str),
        /// Answer the Ok gate, then PUSH event lines, then close — one
        /// event-stream session.
        Stream(&'static str, &'static [&'static str]),
        /// Read the request line, never answer (a wedged compositor).
        Hang,
        /// Accept and close without reading (a dying stream).
        Close,
    }

    /// A fake niri IPC server: binds a Unix listener at a unique path,
    /// accepts one connection per scripted conn (plus anything else
    /// until the deadline), records every request line it receives —
    /// and hands the recording back for the wire-shape assertions.
    fn spawn_fake_niri(
        path: &str,
        conns: &[FakeConn],
    ) -> std::thread::JoinHandle<Vec<String>> {
        let listener = std::os::unix::net::UnixListener::bind(path).expect("bind fake niri");
        listener.set_nonblocking(true).expect("unblock fake niri");
        let conns: Vec<FakeConn> = conns.to_vec();
        std::thread::spawn(move || {
            let mut received = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(4);
            for conn in conns {
                // A bounded accept: a client that must NOT reconnect
                // leaves nothing to accept, and this thread must not
                // wait forever for it.
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return received;
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(e) => panic!("accept fake niri connection: {e}"),
                    }
                };
                if matches!(conn, FakeConn::Close) {
                    continue; // accepted and dropped: a dying stream
                }
                let mut line = String::new();
                std::io::BufRead::read_line(&mut std::io::BufReader::new(&mut stream), &mut line)
                    .expect("read fake niri request");
                received.push(line);
                use std::io::Write;
                match conn {
                    FakeConn::Reply(reply) => {
                        stream.write_all(reply.as_bytes()).expect("write fake reply");
                    }
                    FakeConn::Stream(reply, events) => {
                        stream.write_all(reply.as_bytes()).expect("write fake gate");
                        for event in events {
                            stream.write_all(event.as_bytes()).expect("push fake event");
                            stream.write_all(b"\n").expect("terminate fake event");
                        }
                    }
                    FakeConn::Hang => {
                        // Reply never comes; drop after the client's own
                        // bounded read gives up.
                    }
                    FakeConn::Close => unreachable!(),
                }
                // Dropping `stream` closes the connection, like niri
                // after a one-shot query reply.
            }
            // Script exhausted: keep the listener accepting (and closing)
            // briefly so reconnect storms end deterministically.
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => drop(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => break,
                }
            }
            received
        })
    }

    /// A unique socket path per test run (no cleanup, no collisions).
    fn ipc_socket_path(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(
            "{}/oh-shell-niri-ipc-{tag}-{}-{nanos}",
            std::env::temp_dir().display(),
            std::process::id()
        )
    }

    #[test]
    fn requests_pin_the_captured_2604_wire() {
        // Captured verbatim: the niri 26.04 CLI sends bare JSON-string
        // request lines for the unit variants (one per connection), and
        // `niri msg action quit` sends the struct variant WITH its
        // skip_confirmation field. The replies were captured read-only
        // off the real session socket: queries answer
        // {"Ok":{"Workspaces":[…]}} / {"Ok":{"Windows":[…]}} and the
        // event stream gates on {"Ok":"Handled"}.
        assert_eq!(event_stream_request(), r#""EventStream""#
            );
        assert_eq!(workspaces_request(), r#""Workspaces""#
            );
        assert_eq!(windows_request(), r#""Windows""#
            );
        assert_eq!(
            quit_request(),
            serde_json::json!({"Action":{"Quit":{"skip_confirmation":false}}})
        );
    }

    #[test]
    fn event_stream_forwards_parsed_events_and_skips_the_rest() {
        // One real session: the Ok gate, then a WorkspacesChanged push
        // (verbatim captured shape), an event the bar does not consume
        // (captured live on 26.04), and a garbage line. Only the typed
        // event may reach the shell; the socket EOF ends the session.
        const WS_EVENT: &str = r#"{"WorkspacesChanged":{"workspaces":[{"id":1,"idx":1,"name":null,"output":"DP-2","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":8}]}}"#;
        const UNKNOWN_EVENT: &str = "{\"OverviewOpenedOrClosed\":{\"is_open\":false}}";
        let path = ipc_socket_path("stream-ok");
        let server = spawn_fake_niri(
            &path,
            &[
                FakeConn::Stream(
                    "{\"Ok\":\"Handled\"}\n",
                    &[WS_EVENT, UNKNOWN_EVENT, "not json"],
                ),
                FakeConn::Close,
                FakeConn::Close,
            ],
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let stream_path = path.clone();
        let worker = std::thread::spawn(move || {
            run_stream(&stream_path, &mut |item| {
                let _ = tx.send(item);
            });
        });
        let mut events = Vec::new();
        while let Ok(item) = rx.recv_timeout(Duration::from_secs(6)) {
            events.push(item);
        }
        worker.join().expect("stream worker joins");
        server.join().expect("fake server joins");
        // Exactly one typed event made it through; everything else —
        // unknown names, garbage lines — was dropped, and the budget
        // exhaustion delivered Ended once (bounded degradation, never an
        // exit).
        assert_eq!(
            events,
            vec![
                StreamOut::Event(NiriEvent::WorkspacesChanged(vec![Workspace {
                    id: 1,
                    idx: 1,
                    name: None,
                    output: "DP-2".into(),
                    is_urgent: false,
                    is_active: true,
                    is_focused: true,
                    active_window_id: Some(8),
                }])),
                StreamOut::Ended,
            ]
        );
    }

    #[test]
    fn event_stream_gives_up_after_bounded_failures() {
        // A socket that is not there: three bounded connect failures
        // (the budget), then ONE Ended — the shell keeps its last frame,
        // it never exits.
        let path = ipc_socket_path("stream-dead");
        let (tx, rx) = std::sync::mpsc::channel();
        let stream_path = path.clone();
        let worker = std::thread::spawn(move || {
            run_stream(&stream_path, &mut |item| {
                let _ = tx.send(item);
            });
        });
        let mut events = Vec::new();
        while let Ok(item) = rx.recv_timeout(Duration::from_secs(6)) {
            events.push(item);
        }
        worker.join().expect("stream worker joins");
        assert_eq!(events, vec![StreamOut::Ended]);
    }

    #[test]
    fn reconnect_budget_resets_only_after_an_established_survivor() {
        // The L8 S2 #3 posture, niri side: an accept-then-drop server is
        // indistinguishable from a broken one and must never keep the
        // loop alive forever.
        assert!(!resets_reconnect_budget(false, Duration::from_secs(60)));
        assert!(!resets_reconnect_budget(true, Duration::from_secs(1)));
        assert!(resets_reconnect_budget(true, Duration::from_secs(30)));
        assert!(resets_reconnect_budget(true, SESSION_SURVIVAL_MIN));
    }

    #[test]
    fn event_stream_requires_the_ok_gate() {
        // A session whose subscribe reply is not Ok never establishes:
        // the reconnect budget counts it, and bounded degradation ends
        // the loop with one Ended.
        let path = ipc_socket_path("stream-gate");
        let server = spawn_fake_niri(
            &path,
            &[
                FakeConn::Reply("{\"Err\":\"denied\"}\n"),
                FakeConn::Close,
                FakeConn::Close,
            ],
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let stream_path = path.clone();
        let worker = std::thread::spawn(move || {
            run_stream(&stream_path, &mut |item| {
                let _ = tx.send(item);
            });
        });
        let mut events = Vec::new();
        while let Ok(item) = rx.recv_timeout(Duration::from_secs(6)) {
            events.push(item);
        }
        worker.join().expect("stream worker joins");
        server.join().expect("fake server joins");
        assert_eq!(events, vec![StreamOut::Ended]);
    }

    #[test]
    fn snapshot_synthesizes_workspaces_windows_and_focus() {
        // The startup snapshot / focus-recovery query pair: Workspaces
        // and Windows each ride their OWN connection (the verifier's
        // fresh-query posture), the requests are the captured bare
        // string lines, and the synthesis matches what the real event
        // stream delivers: the window niri marks focused is the focus
        // authority.
        let workspaces_reply = r#"{"Ok":{"Workspaces":[{"id":1,"idx":1,"name":null,"output":"DP-2","is_urgent":false,"is_active":true,"is_focused":false,"active_window_id":8}]}}"#;
        let windows_reply = r#"{"Ok":{"Windows":[{"id":8,"title":"nvim","app_id":null,"pid":100,"workspace_id":1,"is_focused":true,"is_floating":false,"is_urgent":false}]}}"#;
        let path = ipc_socket_path("snapshot-ok");
        let server = spawn_fake_niri(
            &path,
            &[FakeConn::Reply(workspaces_reply), FakeConn::Reply(windows_reply)],
        );
        let events = snapshot_events_bounded(&path, Duration::from_secs(3))
            .expect("snapshot succeeds against the fake");
        assert_eq!(
            server.join().expect("fake server joins"),
            vec![r#""Workspaces"
"#.to_owned(), r#""Windows"
"#.to_owned()]
        );
        assert_eq!(
            events,
            vec![
                NiriEvent::WorkspacesChanged(vec![Workspace {
                    id: 1,
                    idx: 1,
                    name: None,
                    output: "DP-2".into(),
                    is_urgent: false,
                    is_active: true,
                    is_focused: false,
                    active_window_id: Some(8),
                }]),
                // Only the modeled fields survive; is_floating is dropped
                // by the tolerant parse.
                NiriEvent::WindowsChanged(vec![Window {
                    id: 8,
                    title: Some("nvim".into()),
                    app_id: None,
                    pid: Some(100),
                    workspace_id: Some(1),
                    is_focused: true,
                    is_urgent: false,
                    layout: None,
                }]),
                NiriEvent::WindowFocusChanged(Some(8)),
            ]
        );
    }

    #[test]
    fn snapshot_reports_no_focus_when_no_window_is_focused() {
        // An empty (or island-less) session: niri answers null on the
        // real stream, the snapshot synthesizes None, and the shell must
        // CLEAR the island, never keep a stale name.
        let path = ipc_socket_path("snapshot-nofocus");
        let server = spawn_fake_niri(
            &path,
            &[
                FakeConn::Reply("{\"Ok\":{\"Workspaces\":[]}}\n"),
                FakeConn::Reply("{\"Ok\":{\"Windows\":[]}}\n"),
            ],
        );
        let events =
            snapshot_events_bounded(&path, Duration::from_secs(3)).expect("snapshot succeeds");
        server.join().expect("fake server joins");
        assert_eq!(
            events,
            vec![
                NiriEvent::WorkspacesChanged(vec![]),
                NiriEvent::WindowsChanged(vec![]),
                NiriEvent::WindowFocusChanged(None),
            ]
        );
    }

    #[test]
    fn snapshot_rejects_err_and_malformed_replies() {
        // An Err reply is not a snapshot; neither is a reply that does
        // not carry the queried key.
        let path = ipc_socket_path("snapshot-err");
        let server = spawn_fake_niri(
            &path,
            &[
                FakeConn::Reply("{\"Err\":\"denied\"}\n"),
                FakeConn::Reply("{\"Ok\":{\"Wrong\":[1]}}\n"),
            ],
        );
        assert!(snapshot_events_bounded(&path, Duration::from_secs(3)).is_err());
        server.join().expect("fake server joins");

        let path = ipc_socket_path("snapshot-wrongkey");
        let server = spawn_fake_niri(
            &path,
            &[
                FakeConn::Reply("{\"Ok\":{\"Workspaces\":[]}}\n"),
                FakeConn::Reply("{\"Ok\":{\"Wrong\":[1]}}\n"),
            ],
        );
        assert!(snapshot_events_bounded(&path, Duration::from_secs(3)).is_err());
        server.join().expect("fake server joins");
    }

    #[test]
    fn snapshot_bounded_deadline_fires_and_reports_one_error() {
        // A wedged compositor (accepts, reads, never answers) must be
        // bounded by the OVERALL deadline: the caller gets one error —
        // the worker's own bounded read finishes later and is dropped.
        let path = ipc_socket_path("snapshot-hang");
        let server = spawn_fake_niri(&path, &[FakeConn::Hang, FakeConn::Hang]);
        let started = Instant::now();
        let result = snapshot_events_bounded(&path, Duration::from_millis(300));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().expect("fake server joins");
    }

    #[test]
    fn snapshot_on_a_missing_socket_is_one_error() {
        // No listener at all: bounded connect fails fast, one error,
        // no panic — the caller degrades with its one log line.
        let path = ipc_socket_path("snapshot-missing");
        assert!(snapshot_events_bounded(&path, Duration::from_secs(3)).is_err());
    }

    #[test]
    fn tolerates_unknown_fields_and_events() {
        // A future niri adds a field to the workspace payload: parsing must
        // not break.
        let line = r#"{"WorkspacesChanged":{"workspaces":[{"id":7,"idx":1,"name":"dev","output":"DP-2","brand_new_field":[1,2,3]}]}}"#;
        let Some(NiriEvent::WorkspacesChanged(workspaces)) = parse_event(line) else {
            panic!("expected tolerant parse");
        };
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].name.as_deref(), Some("dev"));
        assert!(!workspaces[0].is_urgent);
        // Unknown event names and non-JSON lines are dropped, not errors.
        assert_eq!(parse_event(r#"{"BrandNewEvent":{"x":1}}"#), None);
        assert_eq!(parse_event("not json"), None);
        assert_eq!(parse_event(""), None);
    }
}
