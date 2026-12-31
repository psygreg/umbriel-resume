# umbriel-resume

Resume your previous session after rebooting or shutting down on Umbriel.

`umbriel-resume` is a small Rust CLI that records which apps were running when
an Umbriel session ended — including each window's workspace, layout mode,
size, maximized/fullscreen/pinned/minimized state, floating position, column
and row placement, tab group membership and scratchpad — and relaunches and
re-places them at the next startup. It has no GUI and no interactivity:
Umbriel starts it through `[general] autostart`, it does its job in a few
milliseconds (plus a bounded wait while windows reappear), and it exits.

## How it works

**End of session** (`save-quit` / `save-shutdown` / `save-reboot`): the tool
asks Umbriel over its IPC socket for the list of open toplevel windows
(`umbriel windows --json` data), maps each window to the process that owns it,
groups windows into apps the same way the Apps tabs of
[Resources](https://gitlab.gnome.org/GNOME/Incubator/resources) and
[Mission Center](https://gitlab.com/mission-center-devs/mission-center) do, and
writes one snapshot file. Only after the snapshot is written and fsynced does
it trigger the session-ending action (`session-quit skip_confirmation`,
`systemctl poweroff`, or `systemctl reboot`), so there is no race between
saving and exiting.

**Startup** (`restore`, from `general.autostart`): the tool reads the snapshot
and launches each recorded app with its exact original command line and working
directory. When a recorded process is the inner binary of a wrapper — Nix's
`chromium` wrapper execs `…-chromium-unwrapped/libexec/chromium/chromium`,
distro Firefox scripts exec `/usr/lib*/firefox/firefox`, and `env VAR=… app`
has the same shape — the app's desktop entry `Exec` is used instead, because
only the wrapper sets up the sandbox, library paths and Wayland flags the app
needs. If a recorded binary has since moved or disappeared, it also falls back
to the app's desktop entry `Exec` command. It then watches the compositor for
the freshly opened windows, matches them against the recorded ones, and
re-places each one (see the next section).

### What counts as an "app"

Like the monitors' Apps tabs, only processes that own at least one toplevel
window are considered. This excludes background processes and services by
construction: daemons, D-Bus services and compositing infrastructure own no
toplevels, and layer-shell clients (bars, notification daemons, wallpaper
tools) are not toplevels, so Umbriel never reports them.

Window → process mapping uses the `pid` that Umbriel reports for each window
(X11 windows report `_NET_WM_PID`, or `-1` when they publish none). From there
the tool reads `/proc/<pid>` for the executable, argv and working directory,
and matches desktop entries (by desktop id, `StartupWMClass`, or `Exec` binary
name) for names and for wrapper-aware (or fallback) launch commands.

### Window layout restore

Umbriel exposes its window state directly over IPC (`umbriel windows --json`),
so for every window the snapshot records:

- the **workspace**: named workspaces by name, numbered ones by 1-based
  position and output, plus the workspace's **layout mode**
  (`scrolling`, `dwindle`, `master`, `stacking`);
- the **scratchpad** name when the window lives in one;
- the **size** in logical pixels and the **floating position**;
- the **state**: normal, maximized (including maximize-to-edges), fullscreen,
  windowed fullscreen, pinned, minimized, and stacking **region**;
- the **column**, **row**, tab-group membership (`tabbed`, `tab_index`,
  `tab_hidden`) for the scrolling layout;
- which window was **focused**.

At restore, each spawned app's new windows are matched to the recorded ones
(process-descendant PIDs first, then app-id with a title tiebreak) and placed
via Umbriel IPC actions:

- workspace and output moves (`window-move-to-workspace` by name with
  `create: true`, or by position with repeated moves until the dynamic
  inventory materializes the recorded position; `workspace-move-to-output` for
  named workspaces recorded on another output);
- workspace layout modes (`workspace-switch` + `workspace-set-layout`);
- floating/tiled conversion (`window-toggle-floating`), plus maximized /
  fullscreen / pinned / minimized / region states;
- scrolling column and row order (`column-move-left/right`,
  `window-consume-left`, `window-move-up/down`), resolved against live window
  state because Umbriel's arrangement actions are relative; columns recorded
  as tab groups get `column-set-display tabbed`;
- sizes and floating geometry (`window-set-primary-extent`,
  `window-set-secondary-extent`, `window-move-to top_left`), converting the
  recorded pixel sizes to fractions of the output's usable area (and the
  configured `layout.gap` for tiled columns/rows);
- scratchpad membership (`window-move-to-scratchpad`);
- final focus (`window-focus`, which also switches to the window's workspace).

Maximized/fullscreen/pinned/minimized states are re-verified once after
placement, because some apps restore their own state before the tool acts and
would make a toggle backfire. If an app opens fewer windows than were recorded
(terminals and single-instance apps open one window per launch), the instance
is relaunched up to two more times until the recorded count is matched.

### What is excluded

- Anything Umbriel starts from `[general] autostart` (the array is parsed from
  `config.toml`, following `[include]` / `[include.optional]` file lists and
  environment/tilde expansion) is excluded from the snapshot. At restore time
  the same filter applies again, so an app you have since added to autostart
  is not started twice. This includes `umbriel-resume restore` itself.
- Anything XDG autostart would start anyway at login: restore skips apps whose
  desktop entry appears in `~/.config/autostart` or `/etc/xdg/autostart` and
  applies to Umbriel (or the current `XDG_CURRENT_DESKTOP`).
- The compositor itself, its launcher and `umbriel-resume`.
- Windows that cannot be attributed to anything launchable (no app-id, no PID,
  no desktop entry).
- Duplicate launch commands: several windows of the same app with the same
  argv and working directory produce a single launch. Different invocations
  (e.g. two editors opened on different directories) are recorded and restored
  separately.

## Why keybinds instead of a service manager unit

Umbriel has no end-of-session hook in its configuration: the session ends
through the `session-quit` action (or the service manager stopping the session
target), and a hook on service stop only runs *after* Umbriel has exited — at
which point the window list is gone and apps have lost their compositor
connection. A user-level service that works reliably would have to run
permanently, watching the IPC event stream, which is exactly the daemon this
tool avoids being.

So the tool inverts the problem: the bindings that end the session call
`umbriel-resume` first, and the tool performs the quit/poweroff/reboot itself
after the snapshot is durably written. No service is needed, and there is no
race.

## Building and installing

```bash
cargo build --release
install -Dm755 target/release/umbriel-resume ~/.local/bin/umbriel-resume
```

The only dependencies are `serde` and `serde_json`; the release build is a
single stripped binary (~900 KB, ~10 ms per run).

## Umbriel configuration

Add this to `~/.config/umbriel/config.toml` (validated against the Umbriel
config reference, 1.1):

```toml
[general]
# Relaunch the apps recorded at the last session end. Changes to autostart
# require an Umbriel restart.
autostart = ["noctalia", "umbriel-resume restore"]

[keybinds]
# Logout: record the session, then quit Umbriel without its confirmation dialog.
"Mod+Escape" = "spawn umbriel-resume save-quit"

# Shutdown and reboot: record, then let systemd do the rest. Pick free key
# combos; these replace the example's Mod+Shift+R (cycle width back) bind and
# Mod+Escape's default plain session-quit.
"Mod+Shift+P" = "spawn umbriel-resume save-shutdown"
"Mod+Shift+R" = "spawn umbriel-resume save-reboot"
```

Make sure every way your session can end goes through the tool. If you quit
from the Noctalia session menu or run `umbriel msg session-quit`, bind that
button/script to `umbriel-resume save-quit` (or call `umbriel-resume save
--then quit`) instead. The same applies to whatever keybind or shell script you
use for shutdown/reboot: point it at `save-shutdown`/`save-reboot` instead of
plain `systemctl poweroff`/`reboot`.

If you prefer to keep your existing binds, the general form is
`umbriel-resume save --then quit|poweroff|reboot`; `save-quit` and friends are
shorthands for it. `save` with no `--then` only records the session.

## Command reference

| Command | Effect |
| --- | --- |
| `save [--event e] [--then a]` | Record the current session; optionally then run `a` = `quit`, `poweroff` or `reboot`. |
| `save-quit` | `save --event logout --then quit` |
| `save-shutdown` / `save-poweroff` | `save --event shutdown --then poweroff` |
| `save-reboot` | `save --event reboot --then reboot` |
| `restore [--dry-run] [--no-place]` | Launch the apps from the last snapshot and re-place their windows; `--dry-run` only prints the plan, `--no-place` skips placement. |
| `list` | Show the apps that would be saved right now, with their launch commands — use this to check what the exclusions catch. |
| `clear` | Delete the saved snapshot (e.g. to skip one restore). |

## State file

One snapshot at `$XDG_STATE_HOME/umbriel-resume/session.json` (usually
`~/.local/state/umbriel-resume/session.json`), written atomically (temp file +
fsync + rename) so a power cut can never leave it half-written. Each save
overwrites it completely; nothing accumulates. Version 2 adds per-window
records (see `src/state.rs`).

```json
{
  "version": 2,
  "saved_at_epoch_ms": 1795152392416,
  "event": "shutdown",
  "apps": [
    {
      "name": "Fluxer",
      "desktop_id": "app.fluxer.Fluxer",
      "app_id": "app.fluxer.Fluxer",
      "windows": 1,
      "instances": [
        {
          "argv": ["/usr/bin/flatpak", "run", "app.fluxer.Fluxer"],
          "cwd": null,
          "windows": [
            {
              "title": "Fluxer",
              "workspace": {
                "output": "HDMI-A-1",
                "name": null,
                "named": false,
                "idx": 2,
                "layout": "scrolling"
              },
              "scratchpad": null,
              "floating": false,
              "state": "maximized",
              "maximized": true,
              "maximized_to_edges": false,
              "windowed_fullscreen": false,
              "pinned": false,
              "minimized": false,
              "region": null,
              "pos": null,
              "size": [2528.0, 1374.0],
              "column": 1,
              "row": 1,
              "tabbed": false,
              "tab_index": null,
              "tab_hidden": false,
              "focused": true
            }
          ]
        }
      ]
    }
  ]
}
```

## Limitations and notes

- **Session ends must go through umbriel-resume.** A crash, a plain
  `session-quit` from a leftover bind, or a power button handled by logind
  ends the session without a snapshot; the next restore then replays the last
  successful one. Stopping a systemd/dinit Umbriel session target directly
  also bypasses the snapshot.
- **Named workspaces are created on restore.** Umbriel's
  `window-move-to-workspace` takes `create: true`, so a named workspace does
  not need to be declared to get its windows back; the tool moves it to the
  recorded output. Named **scratchpads** missing from the config still fail
  their move (the `default` scratchpad exists implicitly).
- **Tiled geometry is restored as fractions, not pixels.** Recorded pixel
  sizes are converted using the output's current usable area and the global
  `[layout] gap`; per-workspace gap overrides and changed output scales make
  the result proportional, not pixel-exact. Floating windows use fractions of
  the usable area too, so an app that refuses a requested size keeps its own.
- **Scrolling order is rebuilt; dwindle/master order is best effort.** Only
  the scrolling layout exposes a stable column/row order over IPC; restore
  moves columns and rows there and restores tabbed column display (tab order
  follows row order; which tab was on show is not restored). In dwindle/master
  the tool restores workspace, sizes and states, but the tree order is
  whatever spawning produced — Umbriel has no absolute tile-index action.
- **Floating positions are working-area relative.** `window-move-to top_left`
  measures from the output's usable area; Umbriel clamps positions to keep
  the title bar reachable, so a saved position that no longer fits (output
  resized, different bars) moves inward.
- **Counts are best effort.** One process is one app; if it opens fewer
  windows than recorded, the instance is relaunched (up to twice) to top up.
  A browser with five windows may still come back with fewer if the app
  refuses to cooperate.
- **Monitors.** Windows recorded on an output that is connected again are
  moved back to it; outputs that vanished cause their size/position steps to
  be skipped and the window stays where it opened. The compositor log gets a
  placement-step message for any action Umbriel rejects.
- **Desktop entries are used for names, wrappers and fallbacks.** A desktop
  entry whose `Exec` starts a different program than the saved process (Nix
  packages, `env`-prefixed entries, shell wrappers) is authoritative on restore,
  because the wrapper carries the environment the inner binary needs. Apps
  without a desktop entry are restored from their exact process command line,
  which is the more faithful path anyway.
- **`Terminal=true` apps** are launched bare; wrap them in your terminal
  manually if you use such entries.
- Modal dialogs and portal dialogs that own toplevels can appear in a snapshot
  if one was open when you ended the session; they are harmless to relaunch.

## Testing without a session

For scripting and CI, these environment variables override the live sources:

- `UMBRIEL_RESUME_WINDOWS_JSON` — read the window list from this file (a raw
  array or an `{"ok": [...]}` reply) instead of talking to Umbriel.
- `UMBRIEL_RESUME_WORKSPACES_JSON` — workspace list override.
- `UMBRIEL_RESUME_OUTPUTS_JSON` — output list override (usable-area geometry).
- `UMBRIEL_RESUME_CONFIG` — use this file as the Umbriel config instead of the
  normal search order.
- `UMBRIEL_RESUME_STATE` — use this path as the state file.
- `UMBRIEL_RESUME_PLACE_TIMEOUT_MS` — how long restore waits for app windows to
  appear before placing whatever matched (default 12000).

```bash
UMBRIEL_RESUME_WINDOWS_JSON=windows.json UMBRIEL_RESUME_STATE=/tmp/s.json \
  umbriel-resume save --event shutdown
UMBRIEL_RESUME_STATE=/tmp/s.json umbriel-resume restore --dry-run
```

`UMBRIEL_SOCKET` (or `$XDG_RUNTIME_DIR/umbriel-$WAYLAND_DISPLAY.sock`) selects
the compositor socket, as documented by Umbriel.

## License

GSPL-1.0; see [LICENSE](LICENSE).
