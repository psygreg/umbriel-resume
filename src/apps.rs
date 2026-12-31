//! Groups Umbriel toplevel windows into "apps", the way the Apps tabs of
//! Resources and Mission Center do: an app is a process that owns at least
//! one toplevel window, resolved through desktop entries when possible.
//!
//! This criterion is what excludes "background processes and services" by
//! construction: daemons, D-Bus services and compositing infrastructure own
//! no toplevel windows, so they never appear. Layer-shell clients (bars,
//! notification daemons, wallpaper tools) are not toplevels either, so
//! Umbriel never reports them here.
//!
//! On top of that, apps that Umbriel itself starts from its config
//! (`general.autostart`) are excluded explicitly.
//!
//! Unlike niri, Umbriel's IPC exposes the window state and layout placement
//! directly (`fullscreen`, `maximized`, `maximized_to_edges`,
//! `windowed_fullscreen`, `pinned`, `minimized`, `region`, `column`, `row`,
//! `tabbed`/`tab_index`, floating `x`/`y`/`w`/`h`), so the snapshot records
//! those facts instead of classifying geometry.

use crate::desktop::{self, Database, Entry};
use crate::ipc::{Window, Workspace};
use crate::state::{AppEntry, Launch, WindowRecord, WindowState, WorkspaceRef};
use crate::util;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

/// Names always excluded from the app list, even if not present in the
/// Umbriel config: the compositor, its launcher, and this tool itself.
pub const HARD_EXCLUDED: &[&str] = &["umbriel", "umbriel-resume", "start-umbriel"];

/// Merge config-derived names with the hard-coded exclusions.
pub fn exclusion_set(config_names: HashSet<String>) -> HashSet<String> {
    let mut set = config_names;
    for name in HARD_EXCLUDED {
        set.insert(name.to_string());
    }
    set
}

struct ProcInfo {
    exe: Option<String>,
    argv: Vec<String>,
    cwd: Option<String>,
}

/// Read /proc for `pid`; returns None for kernel threads and zombies (no exe,
/// no argv), which conveniently excludes them as well.
fn read_proc(pid: i32) -> Option<ProcInfo> {
    let base = Path::new("/proc").join(pid.to_string());
    let exe = std::fs::read_link(base.join("exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let argv: Vec<String> = std::fs::read_to_string(base.join("cmdline"))
        .ok()
        .map(|s| {
            s.split('\0')
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let cwd = std::fs::read_link(base.join("cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    if exe.is_none() && argv.is_empty() {
        return None;
    }
    Some(ProcInfo { exe, argv, cwd })
}

/// Find a running process whose executable basename matches `name_l`;
/// used when Umbriel reports a window without a usable PID. Prefers the
/// lowest PID, which is usually the main/parent process.
fn find_proc_by_exe(name_l: &str) -> Option<ProcInfo> {
    let rd = std::fs::read_dir(Path::new("/proc")).ok()?;
    let mut best: Option<(i32, ProcInfo)> = None;
    for child in rd.flatten() {
        let Ok(pid) = child.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if let Some(info) = read_proc(pid) {
            if let Some(exe) = &info.exe {
                if util::basename(exe).to_lowercase() == name_l
                    && best.as_ref().map_or(true, |(b, _)| pid < *b)
                {
                    best = Some((pid, info));
                }
            }
        }
    }
    best.map(|(_, info)| info)
}

/// Build the app list from the compositor's window list.
pub fn collect(
    windows: &[Window],
    workspaces: &[Workspace],
    db: &Database,
    excluded: &HashSet<String>,
) -> Vec<AppEntry> {
    let ws_by_id: HashMap<&str, &Workspace> =
        workspaces.iter().map(|ws| (ws.id.as_str(), ws)).collect();

    struct InstanceAcc {
        key: (String, Option<String>),
        launch: Launch,
    }
    struct Group {
        name: String,
        desktop_id: Option<String>,
        app_id: Option<String>,
        windows: u32,
        instances: Vec<InstanceAcc>,
    }
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();

    for window in windows {
        let app_id = window.app_id.clone().unwrap_or_default();
        let app_id_l = app_id.to_lowercase();

        // 1. Resolve the owning process and any matching desktop entry.
        let mut proc = (window.pid > 0).then(|| read_proc(window.pid)).flatten();
        let mut entry: Option<&Entry> = None;
        if !app_id_l.is_empty() {
            entry = db.by_app_id(&app_id_l);
        }
        if entry.is_none() {
            if let Some(exe) = proc.as_ref().and_then(|p| p.exe.as_deref()) {
                entry = db.by_exec_name(util::basename(exe));
            }
        }
        // Windows without a PID: try to find the process by app id.
        if proc.is_none() && entry.is_none() && !app_id_l.is_empty() {
            proc = find_proc_by_exe(&app_id_l);
            if entry.is_none() {
                if let Some(exe) = proc.as_ref().and_then(|p| p.exe.as_deref()) {
                    entry = db.by_exec_name(util::basename(exe));
                }
            }
        }

        // 2. Skip windows we could never restore: X11 windows owned by
        //    xwayland-satellite that have no desktop entry.
        if entry.is_none() {
            let is_satellite = proc
                .as_ref()
                .and_then(|p| p.exe.as_deref())
                .map(|exe| util::basename(exe).eq_ignore_ascii_case("xwayland-satellite"))
                .unwrap_or(false);
            if is_satellite {
                continue;
            }
        }

        // 3. Exclusions: autostart commands, the compositor, and this tool.
        if is_excluded(&app_id_l, proc.as_ref(), excluded) {
            continue;
        }

        // 4. Grouping key, display name and launch command.
        let exe_lower = proc
            .as_ref()
            .and_then(|p| p.exe.as_deref())
            .map(|e| e.to_lowercase());
        let argv0_lower = proc
            .as_ref()
            .and_then(|p| p.argv.first().cloned())
            .map(|a| a.to_lowercase());
        let key = entry
            .map(|e| e.id.to_lowercase())
            .filter(|k| !k.is_empty())
            .or_else(|| (!app_id_l.is_empty()).then(|| app_id_l.clone()))
            .or_else(|| exe_lower.clone().or(argv0_lower.clone()));
        let Some(key) = key else { continue };

        let name = entry
            .and_then(|e| e.name.clone())
            .or_else(|| (!app_id.is_empty()).then_some(app_id.clone()))
            .or_else(|| exe_lower.as_ref().map(|e| util::basename(e).to_string()))
            .or_else(|| argv0_lower.as_ref().map(|a| util::basename(a).to_string()))
            .unwrap_or_else(|| key.clone());

        let launch = instance(proc.as_ref(), entry);
        let record = window_record(window, &ws_by_id);

        let group = groups.entry(key).or_insert_with(|| Group {
            name,
            desktop_id: entry.map(|e| e.id.clone()),
            app_id: (!app_id.is_empty()).then_some(app_id.clone()),
            windows: 0,
            instances: Vec::new(),
        });
        group.windows += 1;

        if let Some(mut launch) = launch {
            let instance_key = (launch.argv.join("\u{0}"), launch.cwd.clone());
            let acc = if let Some(existing) = group
                .instances
                .iter_mut()
                .find(|acc| acc.key == instance_key)
            {
                existing
            } else {
                group.instances.push(InstanceAcc {
                    key: instance_key,
                    launch: Launch {
                        argv: Vec::new(),
                        cwd: None,
                        windows: Vec::new(),
                    },
                });
                group.instances.last_mut().unwrap()
            };
            if acc.launch.argv.is_empty() {
                acc.launch = Launch {
                    argv: std::mem::take(&mut launch.argv),
                    cwd: launch.cwd.take(),
                    windows: Vec::new(),
                };
            }
            acc.launch.windows.push(record);
        }
    }

    let mut out: Vec<AppEntry> = groups
        .into_values()
        .map(|g| AppEntry {
            name: g.name,
            desktop_id: g.desktop_id,
            app_id: g.app_id,
            windows: g.windows,
            instances: g.instances.into_iter().map(|acc| acc.launch).collect(),
        })
        .collect();
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

fn window_record(window: &Window, ws_by_id: &HashMap<&str, &Workspace>) -> WindowRecord {
    let mut workspace = if window.workspace.is_empty() {
        WorkspaceRef::default()
    } else {
        ws_by_id
            .get(window.workspace.as_str())
            .copied()
            .map(|ws| WorkspaceRef {
                output: ws.output.clone(),
                name: ws.named.then(|| ws.name.clone()),
                named: ws.named,
                idx: ws.index,
                layout: (!ws.layout.is_empty()).then(|| ws.layout.clone()),
            })
            .unwrap_or_default()
    };
    if workspace.name.is_none() && !window.scratchpad.is_empty() {
        // Scratchpad membership replaces the workspace reference, but keep
        // the output so floating size/position can resolve usable geometry.
        workspace = WorkspaceRef {
            output: window.output.clone(),
            ..Default::default()
        };
    }
    let scratchpad = (!window.scratchpad.is_empty()).then(|| window.scratchpad.clone());
    let state = if window.fullscreen {
        WindowState::Fullscreen
    } else if window.maximized || window.maximized_to_edges {
        WindowState::Maximized
    } else {
        WindowState::Normal
    };
    WindowRecord {
        title: window.title.clone(),
        workspace,
        scratchpad,
        floating: window.floating,
        state,
        maximized: window.maximized,
        maximized_to_edges: window.maximized_to_edges,
        windowed_fullscreen: window.windowed_fullscreen,
        pinned: window.pinned,
        minimized: window.minimized,
        region: window.region.clone(),
        pos: window.floating.then_some((window.x, window.y)),
        size: (window.w > 0.0 && window.h > 0.0).then_some((window.w, window.h)),
        column: (window.column >= 0).then_some(window.column as usize + 1),
        row: (window.row >= 0).then_some(window.row as usize + 1),
        tabbed: window.tabbed,
        tab_index: (window.tab_index >= 0).then_some(window.tab_index as usize),
        tab_hidden: window.tab_hidden,
        focused: window.focused,
    }
}

/// Decide the launch command for a window's owning process.
///
/// Prefers the exact command line (that is what "resume this session" means),
/// unless the desktop entry starts a *different executable* — which happens for
/// wrapper launches: the Nix `chromium` wrapper execs
/// `…-chromium-unwrapped/libexec/chromium/chromium`, Fedora's `firefox` script
/// execs `/usr/lib64/firefox/firefox`, and `env VAR=… app`, `sh -c …` and
/// X11-under-a-wrapper have the same shape. Basenames alone cannot tell those
/// apart, so programs are resolved through `PATH` and symlinks; when they
/// differ, the desktop `Exec` is the correct relaunch because only it knows
/// about the wrapper's environment and flags.
fn instance(proc: Option<&ProcInfo>, entry: Option<&Entry>) -> Option<Launch> {
    if let Some(p) = proc {
        let argv: Vec<String> = if p.argv.is_empty() {
            p.exe.as_ref().map(|e| vec![e.clone()]).unwrap_or_default()
        } else {
            p.argv.clone()
        };
        if !argv.is_empty() {
            let agrees = entry.map_or(true, |e| {
                exec_agrees_with_process(e, &argv, p.exe.as_deref())
            });
            if agrees {
                return Some(Launch {
                    argv,
                    cwd: p.cwd.clone(),
                    windows: Vec::new(),
                });
            }
        }
    }
    if let Some(e) = entry {
        if let Some(exec) = &e.exec {
            let argv = desktop::exec_to_argv(exec);
            if !argv.is_empty() {
                return Some(Launch {
                    argv,
                    cwd: e.path.clone(),
                    windows: Vec::new(),
                });
            }
        }
    }
    None
}

/// Does the desktop entry start the same executable the window's process is
/// running? Compared by resolved program, not basename: a wrapper and the
/// binary it execs usually share a name, so a basename check would treat the
/// inner binary as an agreement and record a launch that bypasses the wrapper.
fn exec_agrees_with_process(entry: &Entry, argv: &[String], exe: Option<&str>) -> bool {
    let Some(exec) = &entry.exec else {
        return true;
    };
    let exec_argv = desktop::exec_to_argv(exec);
    let Some(first) = exec_argv.first() else {
        return true;
    };
    // An `Exec` we cannot resolve is not a trustworthy replacement for the
    // command line we actually observed.
    if desktop::resolve_program(first).is_none() {
        return true;
    }
    if let Some(exe) = exe {
        if desktop::same_program(exe, first) {
            return true;
        }
    }
    if let Some(a0) = argv.first() {
        if desktop::same_program(a0, first) {
            return true;
        }
    }
    false
}

fn is_excluded(app_id_l: &str, proc: Option<&ProcInfo>, excluded: &HashSet<String>) -> bool {
    if !app_id_l.is_empty() && excluded.contains(app_id_l) {
        return true;
    }
    if let Some(p) = proc {
        if let Some(exe) = &p.exe {
            if excluded.contains(&util::basename(exe).to_lowercase()) {
                return true;
            }
        }
        if let Some(a0) = p.argv.first() {
            if excluded.contains(&util::basename(a0).to_lowercase()) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn win(id: &str, app_id: Option<&str>, pid: i32) -> Window {
        Window {
            id: id.to_string(),
            title: Some(format!("window {id}")),
            app_id: app_id.map(String::from),
            pid,
            workspace: "ws-1".into(),
            ..Default::default()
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

    fn child_process() -> std::process::Child {
        // A real child process so /proc has something to read. Give the child
        // a moment to finish execve: reading /proc/<pid>/cmdline while the
        // kernel is replacing the arguments can transiently return empty.
        let child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        std::thread::sleep(std::time::Duration::from_millis(100));
        child
    }

    #[test]
    fn groups_windows_by_app_and_dedups_instances() {
        let mut child = child_process();
        let pid = child.id() as i32;
        let db = Database::default();
        let excluded = exclusion_set(HashSet::new());

        let apps = collect(
            &[
                win("w1", Some("sleeptest"), pid),
                win("w2", Some("sleeptest"), pid),
                win("w3", Some("sleeptest"), pid),
            ],
            &[],
            &db,
            &excluded,
        );

        child.kill().ok();
        let _ = child.wait();

        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "sleeptest");
        assert_eq!(apps[0].windows, 3);
        assert_eq!(apps[0].instances.len(), 1); // same argv+cwd deduped
        assert_eq!(apps[0].instances[0].argv, vec!["sleep", "30"]);
        assert!(apps[0].desktop_id.is_none());
        assert_eq!(apps[0].app_id.as_deref(), Some("sleeptest"));
        // All three windows attributed to the single instance.
        assert_eq!(apps[0].instances[0].windows.len(), 3);
    }

    #[test]
    fn excluded_processes_are_skipped() {
        let mut child = child_process();
        let pid = child.id() as i32;
        let db = Database::default();
        let excluded = exclusion_set(set(&["sleep"])); // as if autostart started it

        let apps = collect(&[win("w1", Some("sleeptest"), pid)], &[], &db, &excluded);
        child.kill().ok();
        let _ = child.wait();
        assert!(apps.is_empty());
    }

    #[test]
    fn app_id_exclusion() {
        let db = Database::default();
        let excluded = exclusion_set(set(&["waybar"]));
        let apps = collect(&[win("w1", Some("Waybar"), 0)], &[], &db, &excluded);
        assert!(apps.is_empty());
    }

    #[test]
    fn hard_excluded_names() {
        let db = Database::default();
        let excluded = exclusion_set(HashSet::new());
        let apps = collect(&[win("w1", Some("umbriel-resume"), 0)], &[], &db, &excluded);
        assert!(apps.is_empty());
    }

    #[test]
    fn desktop_entry_provides_launch_when_pid_unknown() {
        let dir = std::env::temp_dir().join(format!("umbriel-resume-apps-{}", std::process::id()));
        let apps_dir = dir.join("applications");
        std::fs::create_dir_all(&apps_dir).unwrap();
        std::fs::write(
            apps_dir.join("testapp.desktop"),
            "[Desktop Entry]\nType=Application\nName=Test App\nExec=testapp --flag\nStartupWMClass=TestAppClass\nPath=/tmp\n",
        )
        .unwrap();
        let db = Database::from_dirs(std::slice::from_ref(&dir));
        let excluded = exclusion_set(HashSet::new());

        let apps = collect(&[win("w1", Some("TestAppClass"), 0)], &[], &db, &excluded);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "Test App");
        assert_eq!(apps[0].desktop_id.as_deref(), Some("testapp"));
        assert_eq!(apps[0].instances[0].argv, vec!["testapp", "--flag"]);
        assert_eq!(apps[0].instances[0].cwd.as_deref(), Some("/tmp"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn window_without_any_resolution_is_dropped_silently() {
        // No app id, no pid: nothing nameable or launchable.
        let db = Database::default();
        let excluded = exclusion_set(HashSet::new());
        let apps = collect(&[win("w1", None, 0)], &[], &db, &excluded);
        assert!(apps.is_empty());
    }

    #[test]
    fn records_workspace_layout_and_flags() {
        let dir =
            std::env::temp_dir().join(format!("umbriel-resume-records-{}", std::process::id()));
        let apps_dir = dir.join("applications");
        std::fs::create_dir_all(&apps_dir).unwrap();
        std::fs::write(
            apps_dir.join("testapp.desktop"),
            "[Desktop Entry]\nType=Application\nName=Test App\nExec=testapp --flag\nStartupWMClass=TestAppClass\nPath=/tmp\n",
        )
        .unwrap();
        let db = Database::from_dirs(std::slice::from_ref(&dir));
        let excluded = exclusion_set(HashSet::new());

        let workspaces = vec![workspace("ws-3", Some(3), "3", false, "DP-1")];
        let mut window = win("w1", Some("TestAppClass"), 0);
        window.workspace = "ws-3".into();
        window.output = Some("DP-1".into());
        window.maximized = true;
        window.column = 1;
        window.row = 0;
        window.tabbed = true;
        window.tab_index = 0;
        window.focused = true;
        window.x = 10.0;
        window.y = 20.0;
        window.w = 800.0;
        window.h = 600.0;

        let apps = collect(&[window], &workspaces, &db, &excluded);
        assert_eq!(apps.len(), 1);
        let record = &apps[0].instances[0].windows[0];
        assert_eq!(apps[0].instances[0].argv, vec!["testapp", "--flag"]);
        assert_eq!(apps[0].instances[0].cwd.as_deref(), Some("/tmp"));
        assert!(!record.workspace.named);
        assert_eq!(record.workspace.idx, Some(3));
        assert_eq!(record.workspace.output.as_deref(), Some("DP-1"));
        assert_eq!(record.workspace.layout.as_deref(), Some("scrolling"));
        assert_eq!(record.state, WindowState::Maximized);
        assert!(record.maximized);
        assert_eq!(record.size, Some((800.0, 600.0)));
        assert_eq!(record.column, Some(2));
        assert_eq!(record.row, Some(1));
        assert!(record.tabbed);
        assert_eq!(record.tab_index, Some(0));
        assert!(record.focused);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn named_workspace_and_scratchpad_are_recorded() {
        let mut child = child_process();
        let pid = child.id() as i32;
        let db = Database::default();
        let excluded = exclusion_set(HashSet::new());
        let workspaces = vec![workspace("ws-2", None, "chat", true, "DP-2")];
        let mut named = win("w1", Some("app"), pid);
        named.workspace = "ws-2".into();
        named.output = Some("DP-2".into());
        named.fullscreen = true;
        let mut scratch = win("w2", Some("app"), pid);
        scratch.workspace = String::new();
        scratch.scratchpad = "terminal".into();
        scratch.output = Some("DP-1".into());
        scratch.floating = true;
        scratch.x = 30.0;
        scratch.y = 40.0;
        scratch.w = 500.0;
        scratch.h = 300.0;

        let apps = collect(&[named, scratch], &workspaces, &db, &excluded);
        child.kill().ok();
        let _ = child.wait();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].instances.len(), 1);
        let records = &apps[0].instances[0].windows;
        assert_eq!(records.len(), 2);
        assert!(records[0].workspace.named);
        assert_eq!(records[0].workspace.name.as_deref(), Some("chat"));
        assert_eq!(records[0].workspace.idx, None);
        assert_eq!(records[0].state, WindowState::Fullscreen);
        assert_eq!(records[1].scratchpad.as_deref(), Some("terminal"));
        assert_eq!(records[1].workspace.output.as_deref(), Some("DP-1"));
        assert!(!records[1].workspace.named);
        assert_eq!(records[1].pos, Some((30.0, 40.0)));
    }

    #[test]
    fn wrapper_launch_prefers_desktop_entry_exec() {
        // Simulate Nix's Chromium: the desktop entry starts `…/bin/chromium`,
        // a wrapper script that execs `…/libexec/chromium/chromium`.
        let dir =
            std::env::temp_dir().join(format!("umbriel-resume-wrapper-{}", std::process::id()));
        let wrapper = dir.join("bin").join("chromium");
        let inner = dir.join("libexec").join("chromium").join("chromium");
        for path in [&wrapper, &inner] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }

        let proc = ProcInfo {
            exe: Some(inner.to_string_lossy().into_owned()),
            argv: vec![inner.to_string_lossy().into_owned()],
            cwd: Some("/tmp".into()),
        };
        let entry = Entry {
            id: "chromium-browser".into(),
            exec: Some(format!("{} %U", wrapper.display())),
            ..Entry::default()
        };

        let launch = instance(Some(&proc), Some(&entry)).expect("launch");
        assert_eq!(launch.argv, vec![wrapper.to_string_lossy().into_owned()]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn same_program_keeps_exact_process_argv() {
        let dir =
            std::env::temp_dir().join(format!("umbriel-resume-sameprog-{}", std::process::id()));
        let app = dir.join("app");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&app, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&app, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        let app_s = app.to_string_lossy().into_owned();
        let proc = ProcInfo {
            exe: Some(app_s.clone()),
            argv: vec![app_s.clone(), "--profile".into(), "work".into()],
            cwd: Some("/tmp".into()),
        };
        let entry = Entry {
            id: "app".into(),
            exec: Some(format!("{app_s} %u")),
            ..Entry::default()
        };

        let launch = instance(Some(&proc), Some(&entry)).expect("launch");
        assert_eq!(launch.argv, vec![app_s, "--profile".into(), "work".into()]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_exec_program_keeps_process_argv() {
        let proc = ProcInfo {
            exe: Some("/definitely/not/here/app".into()),
            argv: vec!["/definitely/not/here/app".into()],
            cwd: None,
        };
        let entry = Entry {
            id: "app".into(),
            exec: Some("/definitely/not/here/other %u".into()),
            ..Entry::default()
        };

        let launch = instance(Some(&proc), Some(&entry)).expect("launch");
        assert_eq!(launch.argv, vec!["/definitely/not/here/app"]);
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
}
