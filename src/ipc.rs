//! Minimal client for Umbriel's IPC socket (`$UMBRIEL_SOCKET`), with an
//! `umbriel windows --json` / `workspaces --json` / `outputs --json` fallback
//! in case the direct handshake ever fails.
//!
//! Wire protocol: one JSON request per line (`{"cmd":"windows"}` or
//! `{"cmd":"action","action":"window-focus","window":"<id>"}`), one JSON reply
//! per line: `{"ok": <value>}` or `{"err": "<message>"}`. Unknown fields may
//! appear across Umbriel versions, so parsing stays tolerant.

use serde::Deserialize;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::Command;

const BIN_HINT: &str = "umbriel-resume";

/// Toplevel window as reported by Umbriel's `windows` query.
///
/// `id` is an ext-foreign-toplevel identifier string (the same id clients
/// receive and the IPC surface reuses), not a number.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Window {
    pub id: String,
    pub title: Option<String>,
    pub app_id: Option<String>,
    /// Workspace id (`ws-<n>`), or empty for a scratchpad window.
    pub workspace: String,
    /// Scratchpad name, or empty outside one.
    pub scratchpad: String,
    pub floating: bool,
    pub fullscreen: bool,
    pub windowed_fullscreen: bool,
    pub maximized: bool,
    pub maximized_to_edges: bool,
    pub pinned: bool,
    pub minimized: bool,
    pub visible: bool,
    pub focused: bool,
    pub urgent: bool,
    pub xwayland: bool,
    /// Owning process id; -1 when unknown (an X11 client without `_NET_WM_PID`).
    pub pid: i32,
    pub output: Option<String>,
    /// 0-based scrolling-layout column/row; -1 outside the scrolling layout.
    pub column: i32,
    pub row: i32,
    pub tabbed: bool,
    /// 0-based place among the tab group's tabs; -1 outside a group.
    pub tab_index: i32,
    pub tab_hidden: bool,
    pub region: Option<String>,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Workspace as reported by Umbriel's `workspaces` query.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Workspace {
    pub id: String,
    /// Display name: the declared name for named workspaces, otherwise the
    /// numeric position as a string.
    pub name: String,
    /// Whether this is a declared/global named workspace.
    pub named: bool,
    pub persistent: bool,
    pub home_output: Option<String>,
    pub occupied: bool,
    pub window_count: i32,
    pub focused_window: String,
    pub urgent: bool,
    pub layout: String,
    pub layout_override: bool,
    /// 1-based position on its output, or null for a parked workspace.
    pub index: Option<u8>,
    pub output: Option<String>,
    pub active: bool,
    pub previous: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Output as reported by Umbriel's `outputs` query.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Output {
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub focused: bool,
    pub active_workspace: String,
    pub position: Point,
    pub logical_size: Size,
    pub usable_area: Rect,
    pub scale: f64,
    pub transform: String,
}

/// Fetch the list of currently open toplevel windows.
pub fn windows() -> Result<Vec<Window>, String> {
    if let Ok(path) = std::env::var("UMBRIEL_RESUME_WINDOWS_JSON") {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read UMBRIEL_RESUME_WINDOWS_JSON={path}: {e}"))?;
        return parse_items(&text, "windows")
            .map_err(|e| format!("invalid UMBRIEL_RESUME_WINDOWS_JSON data: {e}"));
    }
    match fetch_array("windows") {
        Ok(items) => decode_items(items),
        Err(err) => {
            eprintln!("{BIN_HINT}: direct IPC failed ({err}); trying `umbriel windows --json`");
            let out = run_cli_json("windows")?;
            parse_items(&out, "windows")
        }
    }
}

/// Fetch the list of workspaces.
pub fn workspaces() -> Result<Vec<Workspace>, String> {
    if let Ok(path) = std::env::var("UMBRIEL_RESUME_WORKSPACES_JSON") {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read UMBRIEL_RESUME_WORKSPACES_JSON={path}: {e}"))?;
        return parse_items(&text, "workspaces")
            .map_err(|e| format!("invalid UMBRIEL_RESUME_WORKSPACES_JSON data: {e}"));
    }
    match fetch_array("workspaces") {
        Ok(items) => decode_items(items),
        Err(err) => {
            eprintln!("{BIN_HINT}: direct IPC failed ({err}); trying `umbriel workspaces --json`");
            let out = run_cli_json("workspaces")?;
            parse_items(&out, "workspaces")
        }
    }
}

/// Fetch the list of outputs (used for usable-area geometry).
pub fn outputs() -> Result<Vec<Output>, String> {
    if let Ok(path) = std::env::var("UMBRIEL_RESUME_OUTPUTS_JSON") {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read UMBRIEL_RESUME_OUTPUTS_JSON={path}: {e}"))?;
        return parse_items(&text, "outputs")
            .map_err(|e| format!("invalid UMBRIEL_RESUME_OUTPUTS_JSON data: {e}"));
    }
    match fetch_array("outputs") {
        Ok(items) => decode_items(items),
        Err(err) => {
            eprintln!("{BIN_HINT}: direct IPC failed ({err}); trying `umbriel outputs --json`");
            let out = run_cli_json("outputs")?;
            parse_items(&out, "outputs")
        }
    }
}

/// Perform one Umbriel action: `action` is the typed action name, `fields`
/// carries its optional fields (without `cmd`/`action`).
pub fn send_action(action: &str, fields: Value) -> Result<(), String> {
    let mut request = serde_json::Map::new();
    request.insert("cmd".into(), Value::String("action".into()));
    request.insert("action".into(), Value::String(action.into()));
    if let Value::Object(map) = fields {
        for (key, value) in map {
            if key != "cmd" && key != "action" {
                request.insert(key, value);
            }
        }
    }
    let reply = send(&Value::Object(request).to_string())?;
    parse_reply(&reply).map(|_| ())
}

fn run_cli_json(subcommand: &str) -> Result<String, String> {
    let out = Command::new("umbriel")
        .args([subcommand, "--json"])
        .output()
        .map_err(|e| format!("cannot run `umbriel`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`umbriel {subcommand} --json` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("bad utf-8: {e}"))
}

/// Send one JSON request line over the socket, return the reply line.
fn send(request: &str) -> Result<String, String> {
    let path = socket_path()?;
    let stream =
        UnixStream::connect(&path).map_err(|e| format!("cannot connect to {path}: {e}"))?;
    let mut writer = stream.try_clone().map_err(|e| format!("socket: {e}"))?;
    writer
        .write_all(format!("{request}\n").as_bytes())
        .and_then(|_| writer.flush())
        .map_err(|e| format!("cannot write to umbriel socket: {e}"))?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| format!("cannot read from umbriel socket: {e}"))?;
    if line.trim().is_empty() {
        return Err("empty reply from umbriel socket".to_string());
    }
    Ok(line)
}

fn socket_path() -> Result<String, String> {
    if let Ok(path) = std::env::var("UMBRIEL_SOCKET") {
        if !path.is_empty() {
            return Ok(path);
        }
    }
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
    let wayland_display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    if !runtime_dir.is_empty() && !wayland_display.is_empty() {
        return Ok(format!("{runtime_dir}/umbriel-{wayland_display}.sock"));
    }
    Err("UMBRIEL_SOCKET is not set and WAYLAND_DISPLAY/XDG_RUNTIME_DIR are missing; are we running inside an Umbriel session?".to_string())
}

/// Send a query directly over the socket and dig the item array out of the
/// reply.
fn fetch_array(cmd: &str) -> Result<Vec<Value>, String> {
    let request = serde_json::json!({ "cmd": cmd }).to_string();
    let reply = send(&request)?;
    let value: Value = serde_json::from_str(&reply).map_err(|e| format!("bad JSON: {e}"))?;
    reply_array(&value, cmd).cloned()
}

/// Dig the array out of `{"ok":[...]}`, `[...]` or `{"<key>":[...]}`.
fn reply_array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    match value {
        Value::Array(arr) => Ok(arr),
        Value::Object(map) => {
            if let Some(err) = map.get("err").and_then(Value::as_str) {
                return Err(err.to_string());
            }
            if let Some(ok) = map.get("ok") {
                return reply_array(ok, key);
            }
            if let Some(arr) = map.get(key).and_then(Value::as_array) {
                return Ok(arr);
            }
            Err(format!("reply does not contain a `{key}` list"))
        }
        _ => Err("unexpected reply shape".to_string()),
    }
}

fn parse_items<T: for<'de> Deserialize<'de>>(text: &str, key: &str) -> Result<Vec<T>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("bad JSON: {e}"))?;
    reply_array(&value, key)?
        .iter()
        .map(|item| serde_json::from_value(item.clone()).map_err(|e| format!("bad entry: {e}")))
        .collect()
}

fn decode_items<T: for<'de> Deserialize<'de>>(items: Vec<Value>) -> Result<Vec<T>, String> {
    items
        .into_iter()
        .map(|item| serde_json::from_value(item).map_err(|e| format!("bad entry: {e}")))
        .collect()
}

/// Unwrap `{"ok":X}` / `{"err":msg}`.
fn parse_reply(text: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("bad JSON: {e}"))?;
    match &value {
        Value::Object(map) if map.contains_key("ok") => {
            Ok(map.get("ok").cloned().unwrap_or(Value::Null))
        }
        Value::Object(map) if map.contains_key("err") => {
            let msg = map
                .get("err")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            Err(msg.to_string())
        }
        _ => Err("unexpected reply shape".to_string()),
    }
}

/// Ask Umbriel to end the session immediately (skipping its confirmation).
pub fn quit() -> Result<(), String> {
    send_action(
        "session-quit",
        serde_json::json!({ "skip_confirmation": true }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_array() {
        let text = r#"[{"id":"win-1","title":"w","app_id":"foot","pid":42,"workspace":"ws-2"}]"#;
        let windows: Vec<Window> = parse_items(text, "windows").unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "win-1");
        assert_eq!(windows[0].app_id.as_deref(), Some("foot"));
        assert_eq!(windows[0].pid, 42);
        assert_eq!(windows[0].workspace, "ws-2");
    }

    #[test]
    fn parses_full_reply_with_layout_fields() {
        let text = r#"{"ok":[{"id":"win-12","title":"t","app_id":"Alacritty","workspace":"ws-6",
            "scratchpad":"","floating":false,"fullscreen":false,"windowed_fullscreen":false,
            "maximized":true,"maximized_to_edges":false,"pinned":false,"minimized":false,
            "visible":true,"focused":true,"urgent":false,"xwayland":false,"pid":123,
            "output":"DP-1","column":2,"row":0,"tabbed":true,"tab_index":0,"tab_hidden":false,
            "region":null,"x":10,"y":20,"w":500,"h":300}]}"#;
        let windows: Vec<Window> = parse_items(text, "windows").unwrap();
        let w = &windows[0];
        assert_eq!(w.column, 2);
        assert_eq!(w.row, 0);
        assert!(w.maximized);
        assert!(w.tabbed);
        assert_eq!(w.tab_index, 0);
        assert_eq!(w.output.as_deref(), Some("DP-1"));
        assert_eq!((w.x, w.y, w.w, w.h), (10.0, 20.0, 500.0, 300.0));
    }

    #[test]
    fn parses_workspaces_and_outputs() {
        let text = r#"{"ok":[{"id":"ws-2","name":"chat","named":true,"persistent":true,
            "home_output":"DP-2","occupied":true,"window_count":1,"focused_window":"win-1",
            "urgent":false,"layout":"master","layout_override":false,"index":null,
            "output":"DP-2","active":true,"previous":false,"focused":true}]}"#;
        let workspaces: Vec<Workspace> = parse_items(text, "workspaces").unwrap();
        assert!(workspaces[0].named);
        assert_eq!(workspaces[0].index, None);
        assert_eq!(workspaces[0].output.as_deref(), Some("DP-2"));
        assert_eq!(workspaces[0].layout, "master");

        let text = r#"{"ok":[{"name":"DP-1","enabled":true,"focused":true,
            "active_workspace":"ws-1","position":{"x":0,"y":0},
            "logical_size":{"width":2560,"height":1440},
            "usable_area":{"x":0,"y":24,"width":2560,"height":1416},
            "scale":1.25,"transform":"normal"}]}"#;
        let outputs: Vec<Output> = parse_items(text, "outputs").unwrap();
        assert_eq!(outputs[0].usable_area.y, 24);
        assert_eq!(outputs[0].usable_area.height, 1416);
    }

    #[test]
    fn tolerates_unknown_fields_and_missing_defaults() {
        let text = r#"{"ok":[{"id":"win-1","some_future_field":{"x":1}},{"id":"win-2"}]}"#;
        let windows: Vec<Window> = parse_items(text, "windows").unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[1].app_id, None);
        assert_eq!(windows[1].pid, 0);
        assert_eq!(windows[1].column, 0);
    }

    #[test]
    fn rejects_bad_shapes_and_surfaces_errors() {
        assert!(parse_items::<Window>(r#"{"ok":{"workspaces":[]}}"#, "windows").is_err());
        assert!(parse_items::<Window>("not json", "windows").is_err());
        assert_eq!(
            parse_items::<Window>(r#"{"err":"unknown command"}"#, "windows").unwrap_err(),
            "unknown command"
        );
    }

    #[test]
    fn unwraps_replies() {
        assert!(parse_reply(r#"{"ok":null}"#).is_ok());
        assert!(parse_reply(r#"{"ok":true}"#).is_ok());
        assert_eq!(
            parse_reply(r#"{"err":"nope"}"#).unwrap_err(),
            "nope".to_string()
        );
    }
}
