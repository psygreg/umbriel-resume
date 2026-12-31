//! Post-spawn window placement: matches freshly spawned windows against the
//! recorded window records and rebuilds each window's workspace, layout,
//! size, state and position through Umbriel IPC actions.
//!
//! The planning half is a pure function (unit-tested); the executor turns the
//! plan into IPC calls, resolving the few relative operations (reaching a
//! workspace position, ordering columns/rows) against live state because
//! Umbriel's layout actions are relative and focused-window based.

use crate::ipc::{self, Output, Rect, Window, Workspace};
use crate::state::{WindowRecord, WindowState, WorkspaceRef};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::thread;
use std::time::Duration;

/// A recorded window that restore should try to match and place.
pub struct ExpectedWindow {
    /// Index of the instance in the spawn plan (for pid matching).
    pub instance: usize,
    /// App id recorded for the app (for app-id matching).
    pub app_id: Option<String>,
    pub record: WindowRecord,
}

/// One placement action. Pure data, so planning is unit-testable.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    FocusWindow {
        id: String,
    },
    /// Focus the window, then move it to a positional workspace (creating
    /// workspaces on demand by walking the dynamic inventory).
    MoveToWorkspaceByIndex {
        id: String,
        index: u8,
        output: Option<String>,
    },
    /// Focus the window, move it to a named workspace (creating it if
    /// needed), and move the workspace to the recorded output.
    MoveToWorkspaceByName {
        id: String,
        name: String,
        output: Option<String>,
    },
    MoveToScratchpad {
        id: String,
        scratchpad: Option<String>,
    },
    SwitchWorkspace {
        workspace: WorkspaceRef,
        create: bool,
    },
    SetLayout {
        layout: String,
    },
    ToggleFloating {
        id: String,
    },
    /// Put the window's column at `target_column` (1-based); when
    /// `stack_into` is set, position the column one right of the target and
    /// consume the window into the target column (a row/tab).
    ArrangeColumn {
        id: String,
        target_column: usize,
        stack_into: bool,
    },
    ArrangeRow {
        id: String,
        target_row: usize,
    },
    SetColumnDisplay {
        id: String,
        display: String,
    },
    SetPrimaryExtent {
        id: String,
        fraction: f64,
    },
    SetSecondaryExtent {
        id: String,
        fraction: f64,
    },
    /// Position a floating window with `window-move-to top_left`.
    MoveFloatingTo {
        id: String,
        x: i32,
        y: i32,
    },
    ToggleMaximize {
        id: String,
    },
    ToggleMaximizeToEdges {
        id: String,
    },
    ToggleFullscreen {
        id: String,
    },
    ToggleWindowedFullscreen {
        id: String,
    },
    TogglePinned {
        id: String,
    },
    Minimize {
        id: String,
    },
    SetRegion {
        id: String,
        region: String,
    },
}

pub struct Plan {
    pub steps: Vec<Step>,
    pub skipped: Vec<String>,
}

/// Is `child` a descendant process of `ancestor`? (Walks the PPid chain.)
pub fn pid_is_descendant(child: u32, ancestor: u32) -> bool {
    let mut current = child;
    for _ in 0..8 {
        if current == ancestor {
            return true;
        }
        match read_ppid(current as i32) {
            Some(ppid) if ppid > 0 => current = ppid as u32,
            _ => return false,
        }
    }
    false
}

fn read_ppid(pid: i32) -> Option<i32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("PPid:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

/// Match expected windows against the current window list. Only windows that
/// appeared after the pre-spawn snapshot are eligible. Priority: a process
/// descending from one of the instance's spawned pids, then an app-id match
/// with a title tiebreak.
pub fn match_windows(
    expected: &[ExpectedWindow],
    pre_spawn_ids: &HashSet<String>,
    current: &[Window],
    spawned_pids: &HashMap<usize, Vec<u32>>,
    is_descendant: &dyn Fn(u32, u32) -> bool,
) -> Vec<Option<String>> {
    let mut claimed: HashSet<String> = HashSet::new();
    let mut result = vec![None; expected.len()];

    let app_l = |w: &Window| w.app_id.as_ref().map(|a| a.to_lowercase());
    for (i, exp) in expected.iter().enumerate() {
        let candidates: Vec<&Window> = current
            .iter()
            .filter(|w| !pre_spawn_ids.contains(&w.id) && !claimed.contains(&w.id))
            .collect();

        // Rule 1: descendant of one of the spawned processes.
        if let Some(pids) = spawned_pids.get(&exp.instance) {
            if let Some(hit) = candidates
                .iter()
                .find(|w| w.pid > 0 && pids.iter().any(|pid| is_descendant(w.pid as u32, *pid)))
                .copied()
            {
                claimed.insert(hit.id.clone());
                result[i] = Some(hit.id.clone());
                continue;
            }
        }

        // Rule 2: app-id match (title tiebreak).
        let Some(exp_app) = exp.app_id.as_ref().map(|a| a.to_lowercase()) else {
            continue;
        };
        let by_app = |w: &Window| app_l(w) == Some(exp_app.clone());
        let by_title = |w: &Window| match (&exp.record.title, &w.title) {
            (Some(rt), Some(wt)) => rt == wt,
            _ => false,
        };
        let hit = candidates
            .iter()
            .copied()
            .find(|w| by_app(w) && by_title(w))
            .or_else(|| candidates.iter().copied().find(|w| by_app(w)));
        if let Some(hit) = hit {
            claimed.insert(hit.id.clone());
            result[i] = Some(hit.id.clone());
        }
    }
    result
}

fn workspace_key(ws: &WorkspaceRef) -> String {
    format!(
        "{}|{}|{}|{}",
        ws.output.clone().unwrap_or_default(),
        ws.named,
        ws.name.clone().unwrap_or_default(),
        ws.idx.unwrap_or(0)
    )
}

fn live_workspace<'a>(window: &Window, workspaces: &'a [Workspace]) -> Option<&'a Workspace> {
    workspaces.iter().find(|ws| ws.id == window.workspace)
}

fn workspace_matches_live(rec: &WorkspaceRef, live: Option<&Workspace>) -> bool {
    let Some(live) = live else {
        return false;
    };
    if rec.named {
        let Some(name) = rec.name.as_deref() else {
            return false;
        };
        if !live.named || live.name != name {
            return false;
        }
    } else {
        if rec.idx != live.index {
            return false;
        }
    }
    rec.output
        .as_deref()
        .map_or(true, |out| live.output.as_deref() == Some(out))
}

fn usable_for<'a>(outputs: &'a [Output], output: Option<&str>) -> Option<&'a Rect> {
    let name = output?;
    outputs
        .iter()
        .find(|o| o.name == name)
        .map(|o| &o.usable_area)
        .filter(|r| r.width > 0 && r.height > 0)
}

fn clamp_fraction(value: f64, max: f64) -> f64 {
    if !value.is_finite() {
        return 0.5;
    }
    value.clamp(0.1, max)
}

fn tiled_primary_fraction(size: f64, usable: f64, gap: f64, scrolling: bool) -> f64 {
    let raw = if scrolling {
        (size + gap) / (usable + gap)
    } else {
        size / usable
    };
    clamp_fraction(raw, if scrolling { 4.0 } else { 1.0 })
}

fn tiled_secondary_fraction(size: f64, usable: f64, gap: f64, scrolling: bool) -> f64 {
    let raw = if scrolling {
        (size + gap) / (usable + gap)
    } else {
        size / usable
    };
    clamp_fraction(raw, 1.0)
}

/// Build the placement steps from the matched windows.
///
/// Phase order: workspace moves, workspace layout modes, float conversions,
/// scrolling column/row/tab arrangement, sizes, floating positions, stacking
/// regions, maximize, fullscreen, pinning, minimize, final focus.
pub fn plan(
    expected: &[ExpectedWindow],
    matched: &[Option<String>],
    current_windows: &[Window],
    workspaces: &[Workspace],
    outputs: &[Output],
    gap: i32,
) -> Plan {
    let mut steps = Vec::new();
    let mut skipped = Vec::new();
    let gap = gap as f64;

    let pairs: Vec<(&ExpectedWindow, String)> = expected
        .iter()
        .zip(matched)
        .filter_map(|(exp, id)| id.clone().map(|id| (exp, id)))
        .collect();

    let live_of = |id: &str| current_windows.iter().find(|w| w.id == id);
    let live_ws_of = |id: &str| live_of(id).and_then(|w| live_workspace(w, workspaces));

    // Phase 1: workspace / scratchpad moves.
    for (exp, id) in &pairs {
        let Some(live) = live_of(id) else { continue };
        let rec = &exp.record;

        if let Some(pad) = &rec.scratchpad {
            if live.scratchpad != *pad {
                steps.push(Step::MoveToScratchpad {
                    id: id.clone(),
                    scratchpad: Some(pad.clone()),
                });
            }
            continue;
        }

        if rec.workspace.named {
            let Some(name) = rec.workspace.name.clone() else {
                continue;
            };
            let live_ws = live_ws_of(id);
            let already = live_ws.is_some_and(|ws| {
                ws.named
                    && ws.name == name
                    && rec
                        .workspace
                        .output
                        .as_deref()
                        .map_or(true, |out| ws.output.as_deref() == Some(out))
            });
            if !already {
                steps.push(Step::MoveToWorkspaceByName {
                    id: id.clone(),
                    name,
                    output: rec.workspace.output.clone(),
                });
            }
        } else if let Some(idx) = rec.workspace.idx {
            if !workspace_matches_live(&rec.workspace, live_ws_of(id)) {
                steps.push(Step::MoveToWorkspaceByIndex {
                    id: id.clone(),
                    index: idx,
                    output: rec.workspace.output.clone(),
                });
            }
        }
    }

    // Phase 2: restore workspace layout modes for touched workspaces.
    let mut layouts: BTreeMap<String, (WorkspaceRef, String)> = BTreeMap::new();
    for (exp, _) in &pairs {
        let rec = &exp.record;
        if rec.scratchpad.is_some() {
            continue;
        }
        if let Some(layout) = rec.workspace.layout.clone() {
            layouts
                .entry(workspace_key(&rec.workspace))
                .or_insert_with(|| (rec.workspace.clone(), layout));
        }
    }
    for (_, (ws_ref, layout)) in layouts {
        let live = workspaces.iter().find(|ws| {
            if ws_ref.named {
                ws.named && ws_ref.name.as_deref() == Some(ws.name.as_str())
            } else {
                ws_ref.idx == ws.index
                    && ws_ref
                        .output
                        .as_deref()
                        .map_or(true, |out| ws.output.as_deref() == Some(out))
            }
        });
        let matches = live.is_some_and(|ws| ws.layout == layout);
        if !matches {
            steps.push(Step::SwitchWorkspace {
                workspace: ws_ref,
                create: true,
            });
            steps.push(Step::SetLayout { layout });
        }
    }

    // Phase 3: float conversions (stacking windows are always floating).
    for (exp, id) in &pairs {
        let rec = &exp.record;
        if rec.scratchpad.is_some() || rec.workspace.layout.as_deref() == Some("stacking") {
            continue;
        }
        let Some(live) = live_of(id) else { continue };
        if live.floating != rec.floating {
            steps.push(Step::ToggleFloating { id: id.clone() });
        }
    }

    // Phase 4: scrolling column/row/tab arrangement, grouped per workspace.
    let mut scrolling: BTreeMap<String, Vec<&ExpectedWindow>> = BTreeMap::new();
    for (exp, id) in &pairs {
        let rec = &exp.record;
        if rec.scratchpad.is_some() || rec.floating {
            continue;
        }
        if rec.workspace.layout.as_deref() != Some("scrolling") {
            continue;
        }
        if rec.column.is_none() {
            continue;
        }
        let _ = id;
        scrolling
            .entry(workspace_key(&rec.workspace))
            .or_default()
            .push(exp);
    }
    for (_, entries) in scrolling {
        let mut by_column: BTreeMap<usize, Vec<&ExpectedWindow>> = BTreeMap::new();
        for exp in entries {
            by_column
                .entry(exp.record.column.unwrap_or(1))
                .or_default()
                .push(exp);
        }
        let ids: HashMap<*const ExpectedWindow, &String> = pairs
            .iter()
            .map(|(exp, id)| (*exp as *const ExpectedWindow, id))
            .collect();
        let mut column_pointer = 1usize;
        for (_, mut column_entries) in by_column {
            column_entries.sort_by_key(|exp| exp.record.row.unwrap_or(usize::MAX));
            let Some(first) = column_entries.first() else {
                continue;
            };
            let Some(first_id) = ids.get(&(*first as *const ExpectedWindow)).copied() else {
                continue;
            };
            steps.push(Step::ArrangeColumn {
                id: first_id.clone(),
                target_column: column_pointer,
                stack_into: false,
            });
            for extra in column_entries.iter().skip(1) {
                if let Some(extra_id) = ids.get(&(*extra as *const ExpectedWindow)).copied() {
                    steps.push(Step::ArrangeColumn {
                        id: extra_id.clone(),
                        target_column: column_pointer,
                        stack_into: true,
                    });
                }
            }
            for (row_index, exp) in column_entries.iter().enumerate() {
                if let Some(id) = ids.get(&(*exp as *const ExpectedWindow)).copied() {
                    steps.push(Step::ArrangeRow {
                        id: id.clone(),
                        target_row: row_index + 1,
                    });
                }
            }
            if column_entries.iter().any(|exp| exp.record.tabbed) {
                steps.push(Step::FocusWindow {
                    id: first_id.clone(),
                });
                steps.push(Step::SetColumnDisplay {
                    id: first_id.clone(),
                    display: "tabbed".into(),
                });
            }
            column_pointer += 1;
        }
    }

    // Phase 5: sizes, converted to extent fractions against the output's
    // usable area (Umbriel exposes no pixel-size action).
    let mut width_done: HashSet<(String, usize)> = HashSet::new();
    for (exp, id) in &pairs {
        let rec = &exp.record;
        let Some(size) = rec.size else { continue };
        let output_name = rec.workspace.output.as_deref();
        let Some(usable) = usable_for(outputs, output_name) else {
            skipped.push(format!(
                "no usable-area geometry for output `{}`; keeping default size of `{}`",
                output_name.unwrap_or("?"),
                rec.title.as_deref().unwrap_or(id.as_str())
            ));
            continue;
        };
        let u_w = usable.width as f64;
        let u_h = usable.height as f64;

        if rec.floating || rec.scratchpad.is_some() {
            let fx = clamp_fraction(size.0 / u_w, 1.0);
            let fy = clamp_fraction(size.1 / u_h, 1.0);
            steps.push(Step::SetPrimaryExtent {
                id: id.clone(),
                fraction: fx,
            });
            steps.push(Step::SetSecondaryExtent {
                id: id.clone(),
                fraction: fy,
            });
            continue;
        }
        if rec.state != WindowState::Normal {
            continue;
        }
        let scrolling = rec.workspace.layout.as_deref() == Some("scrolling");
        match rec.workspace.layout.as_deref() {
            Some("scrolling") => {
                let Some(column) = rec.column else { continue };
                let key = (workspace_key(&rec.workspace), column);
                if width_done.insert(key) {
                    steps.push(Step::SetPrimaryExtent {
                        id: id.clone(),
                        fraction: tiled_primary_fraction(size.0, u_w, gap, scrolling),
                    });
                }
                steps.push(Step::SetSecondaryExtent {
                    id: id.clone(),
                    fraction: tiled_secondary_fraction(size.1, u_h, gap, scrolling),
                });
            }
            Some("dwindle") | Some("master") => {
                steps.push(Step::SetPrimaryExtent {
                    id: id.clone(),
                    fraction: tiled_primary_fraction(size.0, u_w, gap, scrolling),
                });
                steps.push(Step::SetSecondaryExtent {
                    id: id.clone(),
                    fraction: tiled_secondary_fraction(size.1, u_h, gap, scrolling),
                });
            }
            _ => {}
        }
    }

    // Phase 6: floating positions (working-area relative `window-move-to`).
    for (exp, id) in &pairs {
        let rec = &exp.record;
        if !rec.floating && rec.scratchpad.is_none() {
            continue;
        }
        let Some(pos) = rec.pos else { continue };
        let output_name = rec.workspace.output.as_deref();
        let Some(usable) = usable_for(outputs, output_name) else {
            continue;
        };
        steps.push(Step::MoveFloatingTo {
            id: id.clone(),
            x: (pos.0 - usable.x as f64).round() as i32,
            y: (pos.1 - usable.y as f64).round() as i32,
        });
    }

    // Phase 7: stacking regions.
    for (exp, id) in &pairs {
        let rec = &exp.record;
        if rec.scratchpad.is_some() {
            continue;
        }
        if let Some(region) = &rec.region {
            if rec.workspace.layout.as_deref() == Some("stacking") {
                steps.push(Step::SetRegion {
                    id: id.clone(),
                    region: region.clone(),
                });
            }
        }
    }

    // Phase 8: maximize states.
    for (exp, id) in &pairs {
        let rec = &exp.record;
        if rec.maximized {
            steps.push(Step::ToggleMaximize { id: id.clone() });
        }
        if rec.maximized_to_edges {
            steps.push(Step::ToggleMaximizeToEdges { id: id.clone() });
        }
    }

    // Phase 9: fullscreen states.
    for (exp, id) in &pairs {
        let rec = &exp.record;
        if rec.state == WindowState::Fullscreen {
            steps.push(Step::ToggleFullscreen { id: id.clone() });
        }
        if rec.windowed_fullscreen {
            steps.push(Step::ToggleWindowedFullscreen { id: id.clone() });
        }
    }

    // Phase 10: pinned.
    for (exp, id) in &pairs {
        if exp.record.pinned {
            steps.push(Step::TogglePinned { id: id.clone() });
        }
    }

    // Phase 11: minimize.
    for (exp, id) in &pairs {
        if exp.record.minimized {
            steps.push(Step::Minimize { id: id.clone() });
        }
    }

    // Phase 12: restore the recorded focus last.
    if let Some((_, id)) = pairs.iter().find(|(exp, _)| exp.record.focused) {
        steps.push(Step::FocusWindow { id: id.clone() });
    }

    Plan { steps, skipped }
}

fn action_focus(id: &str, base: Duration) -> Result<(), String> {
    ipc::send_action("window-focus", json!({ "window": id }))?;
    thread::sleep(base);
    Ok(())
}

fn focus_then(
    id: &str,
    action: &str,
    fields: serde_json::Value,
    base: Duration,
) -> Result<(), String> {
    action_focus(id, base)?;
    ipc::send_action(action, fields)?;
    Ok(())
}

fn step_delay(step: &Step, base: Duration) -> Duration {
    match step {
        Step::ToggleMaximize { .. }
        | Step::ToggleMaximizeToEdges { .. }
        | Step::ToggleFullscreen { .. }
        | Step::ToggleWindowedFullscreen { .. }
        | Step::TogglePinned { .. } => base * 3,
        Step::MoveToWorkspaceByIndex { .. }
        | Step::MoveToWorkspaceByName { .. }
        | Step::SwitchWorkspace { .. }
        | Step::MoveToScratchpad { .. } => base * 2,
        _ => base,
    }
}

fn send_step(step: &Step, base: Duration) -> Result<(), String> {
    match step {
        Step::FocusWindow { id } => action_focus(id, base),
        Step::MoveToWorkspaceByIndex { .. }
        | Step::MoveToWorkspaceByName { .. }
        | Step::ArrangeColumn { .. }
        | Step::ArrangeRow { .. } => unreachable!("handled by execute"),
        Step::MoveToScratchpad { id, scratchpad } => {
            let mut fields = json!({});
            if let Some(pad) = scratchpad {
                fields["scratchpad"] = json!(pad);
            }
            focus_then(id, "window-move-to-scratchpad", fields, base)
        }
        Step::SwitchWorkspace { workspace, create } => {
            let mut fields = if workspace.named {
                let name = workspace.name.clone().unwrap_or_default();
                let mut f = json!({ "workspace": name, "create": create });
                if !create {
                    f.as_object_mut().unwrap().remove("create");
                }
                f
            } else {
                json!({ "workspace": workspace.idx.unwrap_or(1) })
            };
            if !workspace.named {
                if let Some(output) = &workspace.output {
                    fields["output"] = json!(output);
                }
            }
            ipc::send_action("workspace-switch", fields)
        }
        Step::SetLayout { layout } => {
            ipc::send_action("workspace-set-layout", json!({ "layout": layout }))
        }
        Step::ToggleFloating { id } => {
            ipc::send_action("window-toggle-floating", json!({ "window": id }))
        }
        Step::SetColumnDisplay { id, display } => focus_then(
            id,
            "column-set-display",
            json!({ "display": display }),
            base,
        ),
        Step::SetPrimaryExtent { id, fraction } => focus_then(
            id,
            "window-set-primary-extent",
            json!({ "fraction": fraction }),
            base,
        ),
        Step::SetSecondaryExtent { id, fraction } => focus_then(
            id,
            "window-set-secondary-extent",
            json!({ "fraction": fraction }),
            base,
        ),
        Step::MoveFloatingTo { id, x, y } => ipc::send_action(
            "window-move-to",
            json!({ "anchor": "top_left", "x": x, "y": y, "window": id }),
        ),
        Step::ToggleMaximize { id } => focus_then(id, "window-toggle-maximize", json!({}), base),
        Step::ToggleMaximizeToEdges { id } => {
            focus_then(id, "window-toggle-maximize-to-edges", json!({}), base)
        }
        Step::ToggleFullscreen { id } => {
            focus_then(id, "window-toggle-fullscreen", json!({}), base)
        }
        Step::ToggleWindowedFullscreen { id } => {
            focus_then(id, "window-toggle-windowed-fullscreen", json!({}), base)
        }
        Step::TogglePinned { id } => focus_then(id, "window-toggle-pinned", json!({}), base),
        Step::Minimize { id } => ipc::send_action("window-minimize", json!({ "window": id })),
        Step::SetRegion { id, region } => {
            focus_then(id, "window-set-region", json!({ "region": region }), base)
        }
    }
}

fn move_to_workspace_by_index(
    id: &str,
    index: u8,
    output: Option<&str>,
    base: Duration,
) -> Result<(), String> {
    for _ in 0..=64 {
        action_focus(id, base)?;
        if let (Ok(windows), Ok(workspaces)) = (ipc::windows(), ipc::workspaces()) {
            if let Some(win) = windows.iter().find(|w| w.id == id) {
                if let Some(ws) = workspaces.iter().find(|ws| ws.id == win.workspace) {
                    let index_ok = ws.index == Some(index);
                    let output_ok = output.map_or(true, |out| ws.output.as_deref() == Some(out));
                    if index_ok && output_ok {
                        return Ok(());
                    }
                }
            }
        }
        let mut fields = json!({ "workspace": index });
        if let Some(output) = output {
            fields["output"] = json!(output);
        }
        ipc::send_action("window-move-to-workspace", fields)?;
        thread::sleep(base * 2);
    }
    Err(format!(
        "window {id} did not reach workspace position {index}"
    ))
}

fn move_to_workspace_by_name(
    id: &str,
    name: &str,
    output: Option<&str>,
    base: Duration,
) -> Result<(), String> {
    action_focus(id, base)?;
    ipc::send_action(
        "window-move-to-workspace",
        json!({ "workspace": name, "create": true }),
    )?;
    thread::sleep(base * 2);
    if let Some(output) = output {
        if let Ok(workspaces) = ipc::workspaces() {
            if let Some(ws) = workspaces.iter().find(|ws| ws.named && ws.name == name) {
                if ws.output.as_deref() != Some(output) {
                    ipc::send_action(
                        "workspace-move-to-output",
                        json!({ "destination": output, "workspace": name }),
                    )?;
                    thread::sleep(base * 2);
                }
            }
        }
    }
    Ok(())
}

fn arrange_column(
    id: &str,
    target_column: usize,
    stack_into: bool,
    base: Duration,
) -> Result<(), String> {
    action_focus(id, base)?;
    let desired = target_column + usize::from(stack_into);
    for _ in 0..64 {
        let Ok(windows) = ipc::windows() else { break };
        let Some(win) = windows.iter().find(|w| w.id == id) else {
            break;
        };
        if win.column < 0 {
            return Err(format!("window {id} has no scrolling column"));
        }
        let current = win.column as usize + 1;
        if current == desired {
            break;
        }
        let action = if current > desired {
            "column-move-left"
        } else {
            "column-move-right"
        };
        action_focus(id, base)?;
        ipc::send_action(action, json!({}))?;
        thread::sleep(base);
    }
    if stack_into {
        action_focus(id, base)?;
        ipc::send_action("window-consume-left", json!({}))?;
        thread::sleep(base);
    }
    Ok(())
}

fn arrange_row(id: &str, target_row: usize, base: Duration) -> Result<(), String> {
    action_focus(id, base)?;
    for _ in 0..64 {
        let Ok(windows) = ipc::windows() else { break };
        let Some(win) = windows.iter().find(|w| w.id == id) else {
            break;
        };
        if win.row < 0 {
            return Err(format!("window {id} has no scrolling row"));
        }
        let current = win.row as usize + 1;
        if current == target_row {
            break;
        }
        let action = if current > target_row {
            "window-move-up"
        } else {
            "window-move-down"
        };
        action_focus(id, base)?;
        ipc::send_action(action, json!({}))?;
        thread::sleep(base);
    }
    Ok(())
}

/// Execute the plan against the live compositor. Relative operations resolve
/// against live window state; failures are logged and skipped so one stale
/// window never aborts the rest of the restore.
pub fn execute(steps: &[Step], base_delay: Duration) -> usize {
    let mut applied = 0usize;
    for step in steps {
        let result = match step {
            Step::MoveToWorkspaceByIndex { id, index, output } => {
                move_to_workspace_by_index(id, *index, output.as_deref(), base_delay)
            }
            Step::MoveToWorkspaceByName { id, name, output } => {
                move_to_workspace_by_name(id, name, output.as_deref(), base_delay)
            }
            Step::ArrangeColumn {
                id,
                target_column,
                stack_into,
            } => arrange_column(id, *target_column, *stack_into, base_delay),
            Step::ArrangeRow { id, target_row } => arrange_row(id, *target_row, base_delay),
            other => send_step(other, base_delay),
        };
        match result {
            Ok(()) => {
                applied += 1;
                thread::sleep(step_delay(step, base_delay));
            }
            Err(e) => eprintln!("umbriel-resume: placement step skipped: {e}"),
        }
    }
    applied
}

/// After placement, re-check the recorded window states once: apps may
/// restore their own state before we act, making a toggle flip the wrong way.
pub fn verify_states(
    expected: &[ExpectedWindow],
    matched: &[Option<String>],
    base_delay: Duration,
) {
    let Ok(windows) = ipc::windows() else { return };
    let mut refocus: Option<String> = None;

    for (exp, id) in expected.iter().zip(matched) {
        let Some(id) = id else { continue };
        let rec = &exp.record;
        let Some(live) = windows.iter().find(|w| w.id == *id) else {
            continue;
        };
        if rec.focused {
            refocus = Some(id.clone());
        }

        if rec.workspace.layout.as_deref() != Some("stacking")
            && live.floating != rec.floating
            && ipc::send_action("window-toggle-floating", json!({ "window": id })).is_ok()
        {
            thread::sleep(base_delay * 2);
        }
        let differs = |live: bool, want: bool| live != want;
        if differs(live.maximized, rec.maximized)
            && focus_then(id, "window-toggle-maximize", json!({}), base_delay).is_ok()
        {
            thread::sleep(base_delay * 3);
        }
        if differs(live.maximized_to_edges, rec.maximized_to_edges)
            && focus_then(id, "window-toggle-maximize-to-edges", json!({}), base_delay).is_ok()
        {
            thread::sleep(base_delay * 3);
        }
        if differs(live.windowed_fullscreen, rec.windowed_fullscreen)
            && focus_then(
                id,
                "window-toggle-windowed-fullscreen",
                json!({}),
                base_delay,
            )
            .is_ok()
        {
            thread::sleep(base_delay * 3);
        }
        let want_fullscreen = rec.state == WindowState::Fullscreen;
        if differs(live.fullscreen, want_fullscreen)
            && focus_then(id, "window-toggle-fullscreen", json!({}), base_delay).is_ok()
        {
            thread::sleep(base_delay * 3);
        }
        if differs(live.pinned, rec.pinned)
            && focus_then(id, "window-toggle-pinned", json!({}), base_delay).is_ok()
        {
            thread::sleep(base_delay * 3);
        }
        if rec.minimized && !live.minimized {
            let _ = ipc::send_action("window-minimize", json!({ "window": id }));
        }
        if live.region != rec.region {
            let action = if rec.region.is_some() {
                "window-set-region"
            } else {
                "window-clear-region"
            };
            let fields = rec
                .region
                .as_ref()
                .map(|r| json!({ "region": r }))
                .unwrap_or_else(|| json!({}));
            if focus_then(id, action, fields, base_delay).is_ok() {
                thread::sleep(base_delay);
            }
        }
    }

    if let Some(id) = refocus {
        let _ = action_focus(&id, base_delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::WorkspaceRef;

    fn window(id: &str, app_id: Option<&str>, ws: &str, pid: i32) -> Window {
        Window {
            id: id.to_string(),
            title: Some(format!("window {id}")),
            app_id: app_id.map(String::from),
            workspace: ws.to_string(),
            pid,
            ..Default::default()
        }
    }

    fn record(ws: WorkspaceRef) -> WindowRecord {
        WindowRecord {
            title: Some("window 1".into()),
            workspace: ws,
            ..Default::default()
        }
    }

    fn ws_ref_named(output: &str, name: &str) -> WorkspaceRef {
        WorkspaceRef {
            output: Some(output.into()),
            name: Some(name.into()),
            named: true,
            idx: None,
            layout: Some("scrolling".into()),
        }
    }

    fn ws_ref_idx(output: &str, idx: u8) -> WorkspaceRef {
        WorkspaceRef {
            output: Some(output.into()),
            name: None,
            named: false,
            idx: Some(idx),
            layout: Some("scrolling".into()),
        }
    }

    fn workspace(id: &str, index: Option<u8>, name: &str, named: bool, output: &str) -> Workspace {
        Workspace {
            id: id.to_string(),
            name: name.to_string(),
            named,
            index,
            output: Some(output.to_string()),
            layout: "scrolling".into(),
            ..Default::default()
        }
    }

    fn output(name: &str) -> Output {
        Output {
            name: name.to_string(),
            enabled: true,
            usable_area: Rect {
                x: 0,
                y: 24,
                width: 1920,
                height: 1056,
            },
            ..Default::default()
        }
    }

    #[test]
    fn matches_by_pid_descendant_then_app_and_title() {
        let expected = vec![
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: record(ws_ref_idx("DP-1", 1)),
            },
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: record(ws_ref_idx("DP-1", 1)),
            },
        ];
        let spawned = HashMap::from([(0usize, vec![100u32])]);
        let descendant =
            |child: u32, ancestor: u32| ancestor == 100 && (101..=102).contains(&child);
        let current = vec![
            window("w10", Some("app"), "ws-1", 101),
            window("w11", Some("app"), "ws-1", 102),
            window("w12", Some("app"), "ws-1", 999),
        ];
        let matched = match_windows(&expected, &HashSet::new(), &current, &spawned, &descendant);
        assert_eq!(
            matched,
            vec![Some("w10".to_string()), Some("w11".to_string())]
        );
    }

    #[test]
    fn title_tiebreak_when_no_pid_match() {
        let expected = vec![ExpectedWindow {
            instance: 0,
            app_id: Some("app".into()),
            record: WindowRecord {
                title: Some(" wanted".into()),
                workspace: ws_ref_idx("DP-1", 1),
                ..Default::default()
            },
        }];
        let spawned = HashMap::from([(0usize, Vec::new())]);
        let mut other = window("w1", Some("app"), "ws-1", 0);
        other.title = Some("other".into());
        let mut wanted = window("w2", Some("app"), "ws-1", 0);
        wanted.title = Some(" wanted".into());
        let matched = match_windows(
            &expected,
            &HashSet::new(),
            &[other, wanted],
            &spawned,
            &|_, _| false,
        );
        assert_eq!(matched, vec![Some("w2".to_string())]);
    }

    #[test]
    fn never_claims_pre_spawn_windows() {
        let expected = vec![ExpectedWindow {
            instance: 0,
            app_id: Some("app".into()),
            record: record(ws_ref_idx("DP-1", 1)),
        }];
        let spawned = HashMap::new();
        let current = vec![window("w1", Some("app"), "ws-1", 0)];
        let pre = HashSet::from(["w1".to_string()]);
        let matched = match_windows(&expected, &pre, &current, &spawned, &|_, _| false);
        assert_eq!(matched, vec![None]);
    }

    #[test]
    fn plan_moves_numbered_and_named_workspaces_and_skips_when_there() {
        let expected = vec![
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: record(ws_ref_idx("DP-1", 3)),
            },
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: record(ws_ref_idx("DP-1", 2)),
            },
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: record(ws_ref_named("DP-2", "chat")),
            },
        ];
        let matched = vec![
            Some("w1".to_string()),
            Some("w2".to_string()),
            Some("w3".to_string()),
        ];
        let workspaces = vec![
            workspace("ws-1", Some(1), "1", false, "DP-1"),
            workspace("ws-3", Some(3), "3", false, "DP-1"),
            workspace("ws-2", Some(2), "2", false, "DP-1"),
        ];
        let current = vec![
            window("w1", Some("app"), "ws-1", 0),
            window("w2", Some("app"), "ws-3", 0),
            window("w3", Some("app"), "ws-1", 0),
        ];
        let plan = plan(&expected, &matched, &current, &workspaces, &[], 8);

        let ws_moves: Vec<&Step> = plan
            .steps
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    Step::MoveToWorkspaceByIndex { .. } | Step::MoveToWorkspaceByName { .. }
                )
            })
            .collect();
        assert_eq!(
            ws_moves,
            vec![
                &Step::MoveToWorkspaceByIndex {
                    id: "w1".into(),
                    index: 3,
                    output: Some("DP-1".into()),
                },
                &Step::MoveToWorkspaceByIndex {
                    id: "w2".into(),
                    index: 2,
                    output: Some("DP-1".into()),
                },
                &Step::MoveToWorkspaceByName {
                    id: "w3".into(),
                    name: "chat".into(),
                    output: Some("DP-2".into()),
                },
            ]
        );
        assert!(plan.skipped.is_empty());
    }

    #[test]
    fn plan_restores_workspace_layout_modes() {
        let mut rec = record(ws_ref_idx("DP-1", 2));
        rec.workspace.layout = Some("master".into());
        let expected = vec![ExpectedWindow {
            instance: 0,
            app_id: Some("app".into()),
            record: rec,
        }];
        let matched = vec![Some("w1".to_string())];
        let workspaces = vec![
            workspace("ws-1", Some(1), "1", false, "DP-1"),
            workspace("ws-2", Some(2), "2", false, "DP-1"),
        ];
        let mut current = vec![window("w1", Some("app"), "ws-2", 0)];
        current[0].column = 0;
        current[0].row = 0;
        let plan = plan(&expected, &matched, &current, &workspaces, &[], 8);
        assert!(plan
            .steps
            .iter()
            .any(|s| matches!(s, Step::SwitchWorkspace { .. })));
        assert!(plan
            .steps
            .iter()
            .any(|s| matches!(s, Step::SetLayout { layout } if layout == "master")));
    }

    #[test]
    fn plan_arranges_scrolling_columns_rows_and_tabs() {
        let rec = |col: usize, row: usize, tabbed: bool| WindowRecord {
            workspace: ws_ref_idx("DP-1", 1),
            column: Some(col),
            row: Some(row),
            tabbed,
            size: Some((800.0, 600.0)),
            ..Default::default()
        };
        let expected = vec![
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: rec(1, 2, true),
            },
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: rec(1, 1, true),
            },
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: rec(2, 1, false),
            },
        ];
        let matched = vec![
            Some("w1".to_string()),
            Some("w2".to_string()),
            Some("w3".to_string()),
        ];
        let workspaces = vec![workspace("ws-1", Some(1), "1", false, "DP-1")];
        let current = vec![
            window("w1", Some("app"), "ws-1", 0),
            window("w2", Some("app"), "ws-1", 0),
            window("w3", Some("app"), "ws-1", 0),
        ];
        let outputs = vec![output("DP-1")];
        let plan = plan(&expected, &matched, &current, &workspaces, &outputs, 8);

        let arrange: Vec<&Step> = plan
            .steps
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    Step::ArrangeColumn { .. }
                        | Step::ArrangeRow { .. }
                        | Step::SetColumnDisplay { .. }
                )
            })
            .collect();
        assert_eq!(
            arrange,
            vec![
                &Step::ArrangeColumn {
                    id: "w2".into(),
                    target_column: 1,
                    stack_into: false
                },
                &Step::ArrangeColumn {
                    id: "w1".into(),
                    target_column: 1,
                    stack_into: true
                },
                &Step::ArrangeRow {
                    id: "w2".into(),
                    target_row: 1
                },
                &Step::ArrangeRow {
                    id: "w1".into(),
                    target_row: 2
                },
                &Step::SetColumnDisplay {
                    id: "w2".into(),
                    display: "tabbed".into()
                },
                &Step::ArrangeColumn {
                    id: "w3".into(),
                    target_column: 2,
                    stack_into: false
                },
                &Step::ArrangeRow {
                    id: "w3".into(),
                    target_row: 1
                },
            ]
        );
        // First column both windows share the width; each row gets a height.
        assert_eq!(
            plan.steps
                .iter()
                .filter(|s| matches!(s, Step::SetPrimaryExtent { .. }))
                .count(),
            2
        );
        assert_eq!(
            plan.steps
                .iter()
                .filter(|s| matches!(s, Step::SetSecondaryExtent { .. }))
                .count(),
            3
        );
    }

    #[test]
    fn plan_floats_sizes_and_positions_with_output_geometry() {
        let rec = WindowRecord {
            workspace: ws_ref_idx("DP-1", 2),
            scratchpad: None,
            floating: true,
            pos: Some((300.0, 224.0)),
            size: Some((960.0, 528.0)),
            ..Default::default()
        };
        let expected = vec![ExpectedWindow {
            instance: 0,
            app_id: Some("app".into()),
            record: rec,
        }];
        let matched = vec![Some("w1".to_string())];
        let workspaces = vec![workspace("ws-1", Some(1), "1", false, "DP-1")];
        let current = vec![window("w1", Some("app"), "ws-1", 0)];
        let outputs = vec![output("DP-1")];
        let plan = plan(&expected, &matched, &current, &workspaces, &outputs, 8);
        assert!(plan
            .steps
            .contains(&Step::ToggleFloating { id: "w1".into() }));
        assert!(plan.steps.contains(&Step::SetPrimaryExtent {
            id: "w1".into(),
            fraction: 0.5
        }));
        assert!(plan.steps.contains(&Step::SetSecondaryExtent {
            id: "w1".into(),
            fraction: 0.5
        }));
        // Position is relative to the usable area (which starts at y=24).
        assert!(plan.steps.contains(&Step::MoveFloatingTo {
            id: "w1".into(),
            x: 300,
            y: 200
        }));
    }

    #[test]
    fn plan_applies_states_and_final_focus() {
        let rec = |state: WindowState, focused: bool| WindowRecord {
            workspace: ws_ref_idx("DP-1", 1),
            state,
            maximized: state == WindowState::Maximized,
            focused,
            size: Some((800.0, 600.0)),
            column: Some(1),
            row: Some(1),
            ..Default::default()
        };
        let expected = vec![
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: rec(WindowState::Fullscreen, false),
            },
            ExpectedWindow {
                instance: 0,
                app_id: Some("app".into()),
                record: rec(WindowState::Maximized, true),
            },
        ];
        let matched = vec![Some("w1".to_string()), Some("w2".to_string())];
        let workspaces = vec![workspace("ws-1", Some(1), "1", false, "DP-1")];
        let current = vec![
            window("w1", Some("app"), "ws-1", 0),
            window("w2", Some("app"), "ws-1", 0),
        ];
        let outputs = vec![output("DP-1")];
        let plan = plan(&expected, &matched, &current, &workspaces, &outputs, 8);
        // Maximized/fullscreen skip size restoration.
        assert!(!plan.steps.iter().any(|s| matches!(
            s,
            Step::SetPrimaryExtent { .. } | Step::SetSecondaryExtent { .. }
        )));
        assert!(plan
            .steps
            .contains(&Step::ToggleFullscreen { id: "w1".into() }));
        assert!(plan
            .steps
            .iter()
            .any(|s| matches!(s, Step::ToggleMaximize { .. })));
        assert!(matches!(
            plan.steps.last(),
            Some(Step::FocusWindow { id }) if id == "w2"
        ));
    }

    #[test]
    fn plan_restores_scratchpad_membership() {
        let rec = WindowRecord {
            workspace: WorkspaceRef {
                output: Some("DP-1".into()),
                ..Default::default()
            },
            scratchpad: Some("terminal".into()),
            floating: true,
            pos: Some((100.0, 148.0)),
            size: Some((960.0, 528.0)),
            ..Default::default()
        };
        let expected = vec![ExpectedWindow {
            instance: 0,
            app_id: Some("app".into()),
            record: rec,
        }];
        let matched = vec![Some("w1".to_string())];
        let current = vec![window("w1", Some("app"), "ws-1", 0)];
        let outputs = vec![output("DP-1")];
        let plan = plan(&expected, &matched, &current, &[], &outputs, 8);
        assert!(plan.steps.contains(&Step::MoveToScratchpad {
            id: "w1".into(),
            scratchpad: Some("terminal".into())
        }));
        assert!(plan
            .steps
            .iter()
            .any(|s| matches!(s, Step::MoveFloatingTo { .. })));
    }
}
