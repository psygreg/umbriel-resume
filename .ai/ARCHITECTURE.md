# umbriel-resume — Architecture

> Companion to `AGENTS.md` (rules) — this document describes *how the project is structured*, not *how to work in it*. User-facing setup (build, Umbriel config snippets, CLI reference) lives in [README.md](../README.md); this file is the internal map.

## 1. What umbriel-resume is

A single-binary Rust CLI that saves the session at end-of-session and restores it at startup, for the Umbriel Wayland compositor. Two invocations, both launched *by Umbriel itself*:

- **Save** (`save-quit` / `save-shutdown` / `save-reboot`, from keybinds): snapshots the running apps — each app, each window's workspace, layout mode, size, maximized/fullscreen/pinned/minimized/region state, floating position, scrolling column/row, tab membership and scratchpad — atomically to a state file, **then** performs the session-ending action itself (`session-quit skip_confirmation` via IPC, or `systemctl poweroff`/`reboot`). Umbriel has no exit hook, so the tool owning the exit is what makes the save race-free.
- **Restore** (`restore`, from `[general] autostart`): relaunches the saved apps with their exact original argv + cwd (or the desktop entry `Exec` when the saved process is a wrapper's inner binary), then matches each freshly opened window to its record and re-places it (workspace, layout mode, size, state, position, column/row/tab order, scratchpad, focus) via Umbriel IPC actions. Restore is bounded-time: it polls for windows with a timeout (`UMBRIEL_RESUME_PLACE_TIMEOUT_MS`, default 12 s) and places whatever matched.

App detection mirrors the "Apps" tabs of Resources/Mission Center: only processes owning at least one toplevel window count — which excludes services/daemons/layer-shell clients by construction — plus explicit exclusion of everything `[general] autostart` starts and everything XDG autostart would start. Launch commands are wrapper-aware: when `/proc` shows a wrapper's `exec` target instead of the program the desktop entry starts (Nix's `chromium` → `chromium-unwrapped`, `env VAR=… app`, shell wrappers), the desktop `Exec` is recorded and used, because only the wrapper supplies the sandbox/library/Wayland environment; this also repairs state files saved before that rule existed.

Everything Umbriel-specific rides on the IPC socket (`$UMBRIEL_SOCKET`, else `$XDG_RUNTIME_DIR/umbriel-$WAYLAND_DISPLAY.sock`), JSON-per-line wire protocol, with an `umbriel windows|workspaces|outputs --json` fallback. Dependencies: `serde` + `serde_json` only; the release binary is ~900 KB stripped and a run is ~10 ms (plus the bounded placement wait on restore).

## 2. Repository tree (annotated)

```
umbriel-resume/
├── Cargo.toml / Cargo.lock   # MSRV 1.75, edition 2021; deps: serde, serde_json
├── README.md                 # user-facing docs (build, config snippet, CLI reference, limitations)
├── LICENSE                   # GSPL-1.0
├── .ai/                      # agent docs: AGENTS.md (rules) + ARCHITECTURE.md (this file)
└── src/
    ├── main.rs               # CLI entrypoint, save/restore orchestration
    ├── ipc.rs                # Umbriel IPC socket client (+ `umbriel ... --json` fallback)
    ├── apps.rs               # window → app grouping, /proc resolution, record extraction
    ├── config.rs             # TOML scanner (autostart, workspace/scratchpad names, gap, includes)
    ├── desktop.rs            # desktop entry database, Exec parsing, XDG autostart ids
    ├── state.rs              # state-file schema + atomic save/load
    ├── place.rs              # window matching + placement plan + executor + state verification
    └── util.rs               # basename, home_dir
```

No build scripts, no CI, no vendoring: the whole contract is `cargo build --release` / `cargo test` / `cargo clippy --all-targets` / `cargo fmt`.

## 3. Runtime flow

```
Umbriel keybind: "Mod+Escape" = "spawn umbriel-resume save-quit"
  └─> main::save()
        ├─ ipc::windows() + ipc::workspaces()      # live snapshot
        ├─ config::load()                          # autostart exclusions, gap, declarations
        ├─ desktop::Database::load()               # desktop entry resolution
        ├─ apps::collect(...)                      # windows → apps → Session (WindowRecords)
        ├─ state::save()                           # tmp + fsync + rename (durable before anything else)
        └─ run_then: ipc::quit() | systemctl poweroff/reboot

Umbriel [general] autostart = ["umbriel-resume restore"]
  └─> main::restore()
        ├─ state::load()                           # older-version tolerance
        ├─ build_spawn_plan()                      # dedup + restore-time exclusions (autostart + XDG)
        ├─ ipc::windows()                          # pre-spawn id snapshot (matching baseline)
        ├─ launch_command() per instance           # saved argv unless desktop Exec is a wrapper
        ├─ spawn each instance (+ desktop-entry Exec fallback on NotFound)
        ├─ place_windows():
        │     poll match_windows() until all matched | timeout
        │     top-up rounds (×2): relaunch instances with still-missing windows
        │     ipc::windows()/workspaces()/outputs() + config::load().gap
        │     place::plan() → place::execute()     # adaptive IPC actions with sleeps
        │     place::verify_states()               # re-check states once, refocus
        └─ summary to stderr
```

Logging goes to stderr (visible in the session journal); `list`/`--dry-run` print to stdout.

## 4. Module map (`src/`)

| File | Role |
|---|---|
| `main.rs` | CLI dispatch (`run`, `parse_save_flags`), `save` flow + `run_then`/`systemctl`, `restore` flow: `build_spawn_plan` (dedup + `is_restore_excluded`), `launch_command` (saved argv unless the desktop `Exec` starts a different resolved program — wrapper-aware, and repairs old state files), `spawn_instance` (desktop-`Exec` fallback when the recorded binary is gone), `place_windows` orchestration (`poll_until`, two top-up rounds), `verify_placement`, `list`, `clear`. |
| `apps.rs` | The app-detection core. `collect()`: windows → apps grouped by desktop id (or app id / exe basename fallback), each app carrying `AppEntry.instances` deduped by (argv, cwd), each instance carrying its `WindowRecord`s. `/proc` resolution: `read_proc` (exe/argv/cwd; None for zombies and kernel threads; `pid <= 0` treated as unknown) and `find_proc_by_exe` for pid-less windows. Record extraction uses Umbriel's explicit IPC state/flags (`fullscreen`, `maximized`, `maximized_to_edges`, `windowed_fullscreen`, `pinned`, `minimized`, `region`, `floating`, x/y/w/h, `column`/`row`, `tabbed`/`tab_index`/`tab_hidden`, `workspace`, `scratchpad`); no geometric classification is needed. Launch decision: `instance()` prefers the exact process argv unless the desktop entry starts a different program (`exec_agrees_with_process`, resolved through `PATH` and symlinks) — the wrapper / Nix / `env`-prefixed case, where the desktop `Exec` is the correct relaunch because the recorded inner binary lacks the wrapper's environment. Exclusions: `exclusion_set`/`HARD_EXCLUDED` (`umbriel`, `umbriel-resume`, `start-umbriel`) + autostart names, `is_excluded` matches app id / exe basename / argv[0] basename, case-insensitive. |
| `ipc.rs` | The only Umbriel-facing module. Tolerant serde structs (`Window`, `Workspace`, `Output` with `Rect`/`Point`/`Size`); `windows()`/`workspaces()`/`outputs()` talk directly to the socket (`{"cmd":"windows"}` → `{"ok":[...]}`/`{"err":"..."}`) and fall back to `umbriel <cmd> --json`; `send_action(name, fields)` builds `{"cmd":"action","action":name, ...fields}`; `quit()` sends `session-quit` with `skip_confirmation: true`. Missing/unknown fields are tolerated across Umbriel versions. |
| `state.rs` | The state-file contract (`STATE_VERSION = 2`): `Session { version, saved_at_epoch_ms, event, apps }`; `AppEntry { name, desktop_id, app_id, windows, instances }`; `Launch { argv, cwd, windows }`; `WindowRecord { title, workspace: WorkspaceRef, scratchpad, floating, state, maximized, maximized_to_edges, windowed_fullscreen, pinned, minimized, region, pos, size, column, row, tabbed, tab_index, tab_hidden, focused }`; `WorkspaceRef { output, name, named, idx, layout }`. Every struct is `#[serde(default)]` so older and future files load. `save()` writes tmp + fsync + rename + dir fsync. Paths overridable via `UMBRIEL_RESUME_STATE`. |
| `place.rs` | The layout engine: a pure, unit-tested `plan()` plus an executor with adaptive steps. `match_windows()`: pre-spawn id filter → pid-descendant claim → app-id + title tiebreak (`pid_is_descendant()` walks `/proc/<pid>/status` PPid chains). `plan()` phase order: workspace/scratchpad moves → workspace layout modes (`SwitchWorkspace` + `SetLayout`) → floating conversion (skips stacking) → scrolling column/row/tab arrangement (`ArrangeColumn`/`ArrangeRow`/`SetColumnDisplay`) → sizes as extent fractions (`SetPrimaryExtent`/`SetSecondaryExtent`; maximized/fullscreen skip) → floating positions (`MoveFloatingTo`, usable-area relative) → stacking regions → maximize/maximize-to-edges → fullscreen/windowed-fullscreen → pinned → minimize → final focus. `execute()` resolves relative steps against live IPC state: repeated positional workspace moves until the dynamic inventory materializes the index; named workspace creation + `workspace-move-to-output`; column repositioning (`column-move-left/right`), stacking (`window-consume-left`) and row ordering (`window-move-up/down`) with a 64-iteration guard. `verify_states()` re-checks floating/maximize/fullscreen/pinned/minimized/region once and refocuses the recorded focused window. |
| `config.rs` | Line-assembling TOML scanner (not a full parser): strips comments, joins multiline arrays/triple strings, understands quoted/literal strings, dotted keys, `[[workspace]]` / `[[scratchpad]]` array tables, `[output.<name>] workspaces`, `[layout] gap`, and `[general] autostart`. Follows `[include]` / `[include.optional]` `files` lists (cycle-guarded, depth ≤ 8, `~`/`$VAR`/`${VAR}` expanded, relative to including file). Includes are applied in list order and the including file last, so a later `autostart` array replaces earlier ones like Umbriel's merge rule. Config path: `UMBRIEL_RESUME_CONFIG` → `UMBRIEL_CONFIG` → `$XDG_CONFIG_HOME/umbriel/config.toml` → `$XDG_CONFIG_DIRS/umbriel/config.toml` → `UMBRIEL_DESKTOP_CONFIG` / `UMBRIEL_DEFAULT_CONFIG`. |
| `desktop.rs` | Freedesktop desktop entry database over XDG data dirs + Flatpak exports (`search_roots`, first match wins); indexes by desktop id, `StartupWMClass`, and `Exec` argv[0] basename. `exec_to_argv()` implements the Exec spec (quoting, `%%`, field codes dropped even inside quotes). `resolve_program()`/`same_program()` resolve program tokens through `PATH` and symlinks, which is what distinguishes a wrapper from the binary it execs. `autostart_desktop_ids()` returns autostart entries that would apply to Umbriel (DesktopNames=Umbriel, or any token in `XDG_CURRENT_DESKTOP`) so restore never double-launches them; Hidden / OnlyShowIn / NotShowIn aware. `try_exec_exists()` gates fallback launches. |
| `util.rs` | `basename()`, `home_dir()`. |

## 5. The state file

`$XDG_STATE_HOME/umbriel-resume/session.json` — one snapshot per save, fully overwritten each time (nothing accumulates). The schema lives in [state.rs](../src/state.rs); the wire example is in the README. Rules that keep restore robust:

- `STATE_VERSION` bumps only on a shape change that old code could not honor. Loading is tolerant both ways: unknown fields ignored, missing fields defaulted (`#[serde(default)]` everywhere), and a *newer* version still loads with a warning.
- v1 files (apps only, no window records) restore apps without placement — `Session::has_window_records()` gates the placement phase.
- The save is durable (fsync of file + directory) *before* any session-ending action runs.

## 6. External contract: Umbriel IPC & config

`ipc.rs`, `apps.rs` and the placement design lean on facts about Umbriel (verified against `noctalia-dev/umbriel` source, 1.1 schema). When touching anything IPC-shaped, treat these as the working contract and re-verify upstream:

- **Socket & wire protocol:** `$UMBRIEL_SOCKET`, else `$XDG_RUNTIME_DIR/umbriel-$WAYLAND_DISPLAY.sock`. One JSON request per line, one JSON reply per line: `{"ok": <value>}` or `{"err": "<message>"}`. Queries are `{"cmd":"windows"|"workspaces"|"outputs"}`. Actions are `{"cmd":"action","action":"<name>",...}`. Action requests are strictly typed: unknown fields, missing required fields, wrong JSON types or empty strings are rejected with the field named. `umbriel <query> --json` is the authoritative CLI fallback.
- **Window ids** are ext-foreign-toplevel identifier strings (e.g. `win-…` / `wlr-…`), not numbers. `windows` entries carry: `id`, `title`, `app_id`, `workspace` (workspace id, empty for scratchpad windows), `scratchpad`, `floating`, `fullscreen`, `windowed_fullscreen`, `maximized`, `maximized_to_edges`, `pinned`, `minimized`, `visible`, `focused` (workspace-local remembered focus), `active` (seat activation), `output`, `pid` (`-1` when unknown for X11), `column`/`row` (0-based, only meaningful in the scrolling layout, `-1` otherwise), `tabbed`, `tab_index` (0-based, `-1` outside a group), `tab_hidden`, `region`, `x`/`y` (tiled: projected layout box; floating: target origin), `w`/`h` (content box), `parent`, `urgent`, `xwayland`, `content_type`, `xdg_tag`, `sandbox_engine`, title-bar/effect fields.
- **Workspaces** entries carry: `id` (`ws-<n>`), display `name` (declared name for named workspaces, numeric label otherwise), `named`, `persistent`, `home_output`, `index` (1-based or `null` for parked), `output` (or `null`), `active`, `focused`, `layout` (`scrolling`/`dwindle`/`master`/`stacking`), `layout_override`, `occupied`, `window_count`, `focused_window`, `urgent`. Named workspaces can be created at runtime with `create: true`; `workspace-switch`/`window-move-to-workspace` create them on the **preferred** output, then `workspace-move-to-output` moves the workspace (and its windows) to another output.
- **Positional workspace selectors** are clamped: on a dynamic output, an index beyond the inventory resolves to the trailing empty workspace, which then gains a window and grows a new trailing workspace. Restore therefore focuses the window and repeats `window-move-to-workspace {"workspace": N, "output": O}` until the live window reports the target index (bounded 64 iterations).
- **Outputs** entries carry `name`, `enabled`, `focused`, `active_workspace`, `position`, `logical_size`, `usable_area {x,y,width,height}` (layout struts/panels excluded), `scale`, `transform`, `modes`, etc. Size/position restore uses `usable_area`.
- **Action targeting:** most layout actions act on the **focused window/column**; `window-focus {"window": id}` both focuses and switches to the window's workspace (and reveals a hidden scratchpad). Actions that accept an explicit optional `window` id: `window-toggle-floating`, `window-minimize`, `window-close`, `window-kill`, `window-move-to`, `window-move-by`, `window-set-opacity`, effect actions. All others need a preceding `window-focus`. `window-move-to-workspace` follows focus.
- **Arrangement actions are relative:** `column-move-left/right`, `column-move-to-first/last`, `window-consume-left/right`, `window-move-up/down` (rows in a column), `column-set-display {display: normal|tabbed}`, `column-focus-tab {index}`. There is no absolute column/row/tile index action; restore resolves each relative move against a fresh `windows` query. Only scrolling exposes stable `column`/`row` order; dwindle/master ordering is whatever spawning produced. Tabs need scrolling or master; `column-set-display` acts on the focused column.
- **Sizing quirks:** `window-set-primary-extent {"fraction": f}` and `window-set-secondary-extent {"fraction": f}` act on the focused window; on a float they set width/height as fractions of the usable area (0.1..1.0), on tiled they set column width (0.1..4.0, >1 only in scrolling) and row/secondary height (0.1..1.0). The scrolling column width fraction relates to pixel width by `fraction = (width + gap) / (viewport + gap)`, where `gap` is the layout's effective gap (global `[layout] gap`, default 8; per-workspace overrides are not parsed). Setting a primary/secondary extent clears maximize/maximize-to-edges on tiled windows; restore skips sizes for maximized/fullscreen records and re-applies states afterwards. `window-toggle-maximize-to-edges` fills the usable area without struts/gaps/borders; `window-toggle-windowed-fullscreen` keeps size/placement.
- **Floating coordinates:** `window-move-to {"anchor":"top_left","x":X,"y":Y,"window":id}` is relative to the output's `usable_area` and takes integers; right/bottom anchors measure inward. Umbriel clamps the result to keep the title bar reachable. Recorded `x`/`y` are absolute layout coordinates, so restore subtracts the recorded output's usable origin.
- **Scratchpads:** `window-move-to-scratchpad {"scratchpad": name}` acts on the focused window and stores it (floating) in the named scratchpad; omitting the name selects the implicit `default` scratchpad (only when no named scratchpads are configured). Unknown named scratchpads are rejected.
- **Workspace layout:** `workspace-set-layout {"layout": "scrolling"|"dwindle"|"master"|"stacking"}` acts on the active workspace of the preferred output, so restore switches (`workspace-switch`) before setting it. `workspace-switch` accepts `{"workspace": name, "create": true}` or `{"workspace": index, "output": name}`.
- **Session end:** `session-quit {"skip_confirmation": true}` ends the session immediately. It is the only quit action used by save; `umbriel msg session-quit` / keybinds outside umbriel-resume bypass the snapshot.
- **Config semantics:** search order is `$XDG_CONFIG_HOME/umbriel/config.toml`, then `$XDG_CONFIG_DIRS/umbriel/config.toml`, then the session default, then packaged `share/umbriel/config.toml`; `-c` selects a file. Includes (`[include] files`, `[include.optional] files`) are applied in list order with the including file last: tables merge, `[[window_rule]]`/`[[workspace]]`/`[[scratchpad]]` lists collect, plain arrays (including `general.autostart`) and scalars are replaced by the last file that sets them. `autostart` commands are shell strings started once with the session and require a restart to change. `[[workspace]] name` declares named workspaces; `[output.X] workspaces = [...]` also names them.
- **Toplevel identity caveat:** Xwayland is in-process; `pid` comes from `_NET_WM_PID`. `xwayland-satellite` (if used manually) reports satellite's pid, which is why desktop-`Exec` launch wins whenever the resolved process disagrees with the desktop entry.

## 7. Testing

- `cargo test` — 53 inline tests: TOML scanner (comments, arrays across lines, dotted keys, includes, cycles, replacement, workspace/scratchpad/gap), Exec parser, program resolution through `PATH`/symlinks, desktop indexing/precedence/autostart rules, wrapper-vs-inner-binary launch selection (save and restore), state round-trip + v1 tolerance, IPC reply/entry parsing (tolerant shapes, lowercase `ok`/`err`), unknown-field tolerance, matching/planning logic (workspaces, layouts, scrolling columns/rows/tabs, floats/extents/positions, states, scratchpads). Tests use per-test temp dirs and the env overrides below; several spawn a real `sleep` child so `/proc` has something to read.
- Live-verification overrides (see README §Testing): `UMBRIEL_RESUME_WINDOWS_JSON`, `UMBRIEL_RESUME_WORKSPACES_JSON`, `UMBRIEL_RESUME_OUTPUTS_JSON`, `UMBRIEL_RESUME_CONFIG`, `UMBRIEL_RESUME_STATE`, `UMBRIEL_RESUME_PLACE_TIMEOUT_MS`.
- A temporary end-to-end harness (fake Unix-socket Umbriel IPC server + real spawned apps) was used during development to exercise `save`, `save-quit`, `list`, `restore --dry-run`, `restore` (top-up, workspace creation/move, layout, scroll arrangement/tabs, extents, floating placement, focus) and `clear`; anything IPC-shaped beyond the unit tests gets verified against a running Umbriel session before it is considered done (see AGENTS.md — that is what the temporary-test-harnesses rule means here in practice).
