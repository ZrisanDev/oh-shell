//! Typed niri IPC events, parsed from `niri msg --json event-stream` lines.
//!
//! Push, never polled: each line is one single-key JSON object mapping an
//! event name to its payload. Parsing is deliberately loose — unknown event
//! names return `None` and unknown payload fields are ignored, so a
//! compositor update can never break the bar (F5 S1). The event types
//! mirrored here are exactly the ones the bar consumes; everything else
//! (layout details, focus timestamps, casts) stays out of the model.

use serde::Deserialize;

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
