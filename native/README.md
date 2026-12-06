# DDG — Development, builds, testing, and Docker

This guide covers running the GPUI app for development on macOS arm64 and building and verifying the multi-host components (`ddg-terminal-server`, `ddg-host`, and `docker/`). GPUI is the only way to run the desktop app.

## Install the macOS release

Extract the release archive ending in `darwin-arm64.app.zip` for Apple Silicon or `darwin-x86_64.app.zip` for Intel, then move `DDG.app` to a writable Applications folder. The current build pipeline targets macOS 11.0 for both the app and source-built Ghostty VT on Apple Silicon and Intel. This build target does not establish physical-hardware compatibility on macOS 11–12 or change the requirements of older downloads.

When you run `ddg machine add --install`, `ddg machine install`, or the GUI machine installer from Apple Silicon to an Intel Mac, only the two daemons from the same release version are transferred over SSH. Before transfer, DDG checks the checksum, app signature, Team ID, Gatekeeper assessment, and architecture. Offline installation still requires a cached copy of the same version that passes verification. An unpublished version or unsigned development binaries cannot bypass these checks.

## Verification environment

Use the latest stable Rust. The verification snapshot below was recorded on 2026-11-26 and does not set a minimum supported Rust version. CI does not run a separate MSRV job.

- macOS 26.6.2 arm64, Rust 1.100.0, Xcode 27.0 and Metal Toolchain, GPUI 0.2.2 (Apache-2.0), Ghostty VT 1.0.1 (MIT)
- Linux container verification: Docker 29.9.3 (linux/arm64), static `libghostty-vt 1.0.1` built with Zig 0.17.1, Debian Bookworm slim with `tini` and non-root `openssh-server`
- If `xcrun -sdk macosx metal --version` fails, install the toolchain with `xcodebuild -downloadComponent MetalToolchain`.

## Set up Ghostty VT 1.0.1 and run locally

From the repository root on macOS, build Ghostty VT for your Mac's architecture and keep the exports in the same shell as Cargo. Keep the output directory for subsequent builds or tests.

```sh
vt_out=$(mktemp -d "${TMPDIR:-/tmp}/ddg-ghostty-vt.XXXXXXXX") &&
  scripts/release/setup-macos.sh --out-dir "$vt_out" &&
  export GHOSTTY_VT_LIB_DIR="$vt_out/lib" MACOSX_DEPLOYMENT_TARGET=11.0 &&
  cargo +stable build -p ddg-terminal-server -p ddg-agents-host &&
  cargo +stable run -p ddg-agents-native
```

For local development on newer macOS, the [official prebuilt XCFramework](https://lib.ghostty.org/vt/installing.html) is an optional shortcut. Verify `ghostty-vt-1.0.1.xcframework.zip` against SHA-256 `c0f9631277f726154c8f521954d17cdc41aac4626fc0df8cf925a19ee58e829b`, extract it, and set `GHOSTTY_VT_LIB_DIR` to its `macos-arm64_x86_64` directory. The prebuilt archive contains objects targeting macOS 13.0; use the source build above for macOS 11.0 release validation.

When launched, `ddg-native` automatically connects to `ddg-host` for the default profile in `~/.config/ddg/hosts.json` (the local machine if not configured). If the local host is not running, it starts `ddg-host serve` and `ddg-terminal-server core` in detached sessions (`setsid`).

## UI behavior and keyboard shortcuts

- **Live settings reload:** Changes to `hosts.json` or `ui.json` take effect without restarting the app. Changing only machine names or order preserves existing connections and open rooms and tabs. If a file becomes invalid, the last valid settings stay in effect. Deleting a file resets only its settings to defaults.
- **Rooms, multi-machine sidebar, and machine setup:** When `~/.config/ddg/hosts.json` has one machine (local by default), the `Rooms` section shows a flat room list and a `+` button. Use `Add Machine` at the bottom of the sidebar to add `SSH` (enter a target or paste a command such as `ssh -i ... -p ... user@host`, with quick selection from `~/.ssh/config`), `Docker` (auto-detect running containers or paste a `docker exec` command), or `Container SSH`. Use `Test Connection` to verify the connection first. If it fails, the app explains the cause and lets you copy a diagnostic command. With two or more machines, `Rooms` contains collapsible sections for each machine. Each section has its own `+` button to create rooms, a `✎` icon on hover for settings or removal, and a status dot: green for connected, yellow for connecting or reconnecting, red for authentication or host-key errors, and gray for disconnected. Removing a machine only detaches it from the list; it does not terminate remote sessions. Use the `✎` icon that appears when you hover over a room to rename it. A blank name uses the folder name from the first tab's path.
- **Settings:** Select the gear next to `Add Machine` at the bottom of the sidebar to access `Agent Settings`, `Machine Settings`, and `Version Info` in one window. `Add Machine` still opens the add form directly. Instead of a separate version row, use `Version Info` to see the current version offline or select `Check Now` to look for updates. You can also get there from the update banner or `Check for Updates...` in the macOS app menu.
- **Split panes:** Use the shortcuts below to split the current pane side by side or top to bottom and start a new session, zoom or unzoom a pane, or move the selected pane to its own tab. Pane zoom applies only to the current window. Split tabs show the number of panes. Dragging the divider resizes panes immediately; releasing it saves their sizes to the host.
- **Drag and drop files:** Drop a file or folder from Finder or another app onto a pane to focus it. If you have control, the path is entered in that pane with shell special characters escaped.
- **Single controller and session lifetime:** Focusing a terminal in an active window automatically takes control of that session, including from another Native instance or `ddg session attach`. Only the selected pane, Background Peek, or Plugin TUI Overlay can send input or resize. Blur pauses input and resizing without releasing control. A CLI attachment does not automatically regain control when you return to it; reconnect with `--force`. Closing the window, pressing `⌘+Q`, or losing the network connection only **detaches** the client, so the PTY keeps running on the host. The tab’s `×` button and `⌘+W` / `Ctrl+W` end the focused session without a confirmation dialog. On hosts that support recursive close, ending a running, non-plugin session also ends its eligible running background descendants on the same host. A branch stops at a promoted (visible), plugin-owned, remote, stopped, or busy session. Native attempts recursive close without a capability flag. If an older host explicitly reports that the method is unsupported, Native rechecks the live catalog, then closes only the selected session without an upgrade prompt. Background children remain running and accessible in Peek. The legacy single-close request does not carry a generation guard, so a restart after the recheck can still race it. Update Native before or alongside the host to avoid the refusal notice in older Native builds.
- **Restore after reboot:** After a host reboot or container restart, existing tabs are restored with the status `Stopped after reboot (not restarted automatically)`. Use `Start New Session` to start a new PTY.

| Action | macOS | Windows/Linux (key mappings verified) |
|---|---|---|
| Settings | `⌘+,` | `Ctrl+Shift+,` |
| Find in the current terminal | `⌘+F` | `Ctrl+Shift+F` (`Ctrl+F` is sent to the terminal) |
| New room | `⌘+N` | `Ctrl+N` |
| New tab / close current tab | `⌘+T` / `⌘+W` | `Ctrl+T` / `Ctrl+W` |
| Previous / next tab (wraps) | `⌘+Shift+[` / `⌘+Shift+]` | `Ctrl+Shift+[` / `Ctrl+Shift+]` |
| Previous / next room (wraps) | `⌘+Shift+←` / `⌘+Shift+→` | `Ctrl+Shift+←` / `Ctrl+Shift+→` |
| Previous / next agent (wraps) | `⌘+Shift+↑` / `⌘+Shift+↓` | `Ctrl+Shift+↑` / `Ctrl+Shift+↓` |
| Select tab 1–9 | `⌘+1`–`9` | `Ctrl+1`–`9` |
| Zoom entire UI in / out / reset to 100% | `⌘++` / `⌘+-` / `⌘+0` | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |
| Split side by side | `⌘+D` | `Ctrl+Shift+D` |
| Split top to bottom | `⌘+Shift+D` | `Ctrl+Shift+E` |
| Move focus between split panes | `⌘+Option+Arrow` | `Ctrl+Alt+Arrow` |
| Zoom / unzoom pane | `⌘+Shift+Enter` | `Ctrl+Shift+Enter` |
| Move pane to its own tab | `⌘+Shift+U` | `Ctrl+Shift+U` |

**Terminal Find** searches only the current pane's active screen (including TUI screens) and the local scrollback still held by the client, even in read-only panes. The default scrollback budget is 4 MiB. On connect or reconnect, the host replays up to the last 2,000 lines. Find does not search the full server logs or send the query to the PTY or host. Queries are plain text, not regular expressions, with ASCII case-insensitive matching. Pasting uses only the first line, and queries are limited to 1,024 characters. Find shows the newest match first. Use `Enter` or `↑` to cycle to older matches, and `Shift+Enter` or `↓` to cycle to newer ones. Closing Find with `Esc` or `×` preserves the scroll position.

`Ctrl+Shift+Tab` and `Ctrl+Tab` also cycle through the previous and next tab, respectively.

The sidebar list area is split 60:40 by default between `Rooms` at the top and `Agents` at the bottom. Drag the divider up or down to adjust their heights. Each list scrolls independently.

Room shortcuts cycle in sidebar order through visible rooms on all connected machines whose current catalog has been received. Switching expands the destination machine automatically and preserves the destination room's selected tab, pane focus, and zoom state. It does not move sessions between rooms or machines.

Working indicators in tabs and the sidebar keep spinning while visible, even when another window has keyboard focus. When the window stops drawing, the animation waits until the indicator is painted again.

Only top-level agents can be pinned. Pinning or unpinning one moves its entire tree together; children added later follow their parent automatically.

Agent shortcuts cycle through Pinned, then the status groups below, visiting parents before children in each tree. Collapsed items are included. The shortcuts use the latest catalog from each connected machine and visit agents in visible rooms as well as running background agents, skipping sessions that are closing. Background items open in Peek and request control after the preview attaches. If the current pane is not in the list, `↓` selects the first item and `↑` selects the last. Switching expands the destination section and any collapsed ancestors, and focuses the corresponding pane even within a split tab.

The room and agent shortcuts work only when a regular terminal in the active window has focus, including in read-only mode. Only agent shortcuts work in Peek. While Peek controls the session, `Esc` goes to the terminal; use **Close preview** or `⌘W` / `Ctrl+W` to detach and release control without ending the session. **End session** instead ends the session immediately, without a confirmation dialog, using the same recursive close rules as a tab close. If the host does not support cascade close, Native leaves the session running and asks you to update to a matching Host build. Plugin-owned sessions use direct single-session close instead. **Close preview** remains available while the end request is pending. Plugin TUI Overlays also take control on focus; use **Detach (⇧Esc)** or `Ctrl-]` to detach without terminating the process. Room and tab shortcuts do not work in Peek. Terminal Find, modals and forms, menus, the launcher, an active paste confirmation, and IME composition keep their own input handling. Shortcuts do not switch rooms or agents while you drag a split divider. If you cannot use a shortcut, click the room or agent in the sidebar.

A session that started at the default 80×24 because no measured view or explicit size was available is resized once to fit the first measured active Peek view (or an interactive `ddg session attach --readonly`). This does not change who has control. Later read-only window resizes or reconnects do not resize the PTY, and an explicitly requested 80×24 size is preserved. Both the host and terminal server must support this behavior.

Simultaneous requests are resolved in host processing order. Native does not reclaim control after demotion until a new focus action. The v1 claim resolves a tab ID on the host, not an expected PTY or run generation: if a restart races an already-sent claim, the host may grant it on the replacement PTY. Native scopes input and live resize to the accepted attachment; rejecting a stale completion does not undo a host-side grant.

UI zoom scales the whole interface, including the terminal font, from 50% to 200% in 10-percentage-point steps. You can use `=` instead of `+`. Click the zoom indicator on the right of the tab bar to reset to 100% (15.4px UI font, 13.2px terminal font). The app still applies the zoom and other preferences saved in v2. It ignores v1 and uses defaults instead. The app saves zoom in `~/.config/ddg/ui.json` (or in the configuration directory selected by `DDG_CONFIG_DIR` or `XDG_CONFIG_HOME`, if set).

## Completion and attention notifications

In **Settings → Notifications**, configure macOS local notifications, in-app notifications, and the system notification sound separately. All three are On by default and are stored in the v2 settings in `ui.json`. If saving fails, the previous value stays in effect. macOS permissions are separate. If you denied permission, use **Open System Settings** in Settings to change it.

- After the initial catalog arrives, the app notifies only when an agent newly enters Done, Blocked, or Error. A normal shell exit, a status already present at subscription time, or a hidden session removed without a final status signal does not trigger a notification.
- When the window is inactive, the app uses macOS Notification Center. When the window is active but the tab is not visible, it uses an in-app toast. Currently visible split panes do not even play a sound. Disabling one channel does not fall back to another.
- Notification Center shows only safe status and name information. A sanitized one-line message appears only in the app. Clicking a notification goes to the same run generation and opens a running hidden tab in Peek and requests control after attaching. A notification for a tab that has been removed or restarted does not change the selection or any form being edited.
- Notification Center is supported only in the packaged `DDG.app`. In-app toasts and system sounds also work in unbundled macOS development runs. Other platforms support in-app toasts but not system sounds. Actual notification delivery and sound are subject to macOS notification and Focus settings.

## Built-in agent presets

- When the app connects to the local host, it automatically registers detected Pi, Antigravity, Codex, OpenCode, and Claude Code profiles in `agents.json`. It leaves existing profiles and the default agent unchanged. It does not automatically register profiles on remote machines.
- In `Detected` under Agent Settings, choose which machine to scan or refresh the results. This selection is separate from the edit target in Per-Machine Overrides. Add detected entries to the draft in the dialog, where you can edit or cancel them. They appear in the launcher only after `Save`. The launcher lists only saved profiles. Older hosts and inconclusive results are distinguished from a confirmed absence.
- If the GUI has already recorded a preset in `ui.json`, it does not restore it automatically after you delete it and restart. You can explicitly re-register it through `Detected` or the CLI. It may be registered automatically again if you added and deleted it with the CLI before first opening the GUI, or if you cleared the history in `ui.json`. Conversely, if only the history was saved during automatic registration, you must add it explicitly.

```sh
ddg agent presets --host local --json  # Show detection and registration status
ddg agent presets --no-detect          # List built-in presets without connecting to a host
ddg agent add --preset pi              # Register one profile without detection
ddg agent add --detected --host local  # Register only detected, unregistered profiles
ddg agent ls                           # Show only saved profiles
ddg run pi                             # Run the saved Pi profile interactively
```

`--detected` does not overwrite existing profiles or change the default agent. If nothing is detected and some or all results are inconclusive, it returns an error. With `--preset`, explicitly passing `--default` makes that profile the default. The detection host determines only where the scan runs; it does not pin the registered profile to a machine.

On macOS and Linux (including remote targets), a new commandless terminal starts a supported default shell as a login shell. Explicit commands still launch directly. Windows commandless terminals still use `COMSPEC`/`cmd.exe`.

An eligible Unix Holder probes login startup files once at startup to get the `PATH` for preset detection and session commands; explicit command `PATH` overrides still win. Detection scans only absolute entries and does not run a shell or execute candidate binaries during the RPC. Restart the Holder to refresh its path after login-profile changes; reconnecting will not refresh it. On Windows, detection looks for directly executable `.exe` files; `.cmd`, `.bat`, and `.ps1` wrappers alone may yield `unknown`.

Strict reboot Resume uses a separate cached lookup path in `ddg-host`. Local Docker discovery, `docker exec` connections, and buildx try inherited `PATH` first and use a cached login `PATH` on a miss, including from Finder. Neither lookup changes the process-wide `PATH`. Set `DDG_DISABLE_LOGIN_PATH_IMPORT=1` before starting the relevant process to skip the probe; commandless terminals still launch supported Unix shells as login shells.

## Tests and schema checks

```sh
# Test the entire workspace (proto, vt, terminal-server, host, plugin, transport, native)
cargo build -p ddg-terminal-server -p ddg-agents-host
cargo test --workspace

# Check libghostty-vt initialization only
cargo run -p ddg-agents-native -- --check-vt

# Update OpenRPC schemas when the protocol changes
DDG_UPDATE_SCHEMA=1 cargo test -p ddg-agents-proto
```

## Build and verify the Docker runtime

```sh
# Build the minimal three-stage, non-root image (Zig 0.17.1, libghostty-vt 1.0.1, Rust release)
docker build -f docker/Dockerfile -t ddg-host:latest .

# Start Docker Compose (only docker exec -i by default; set DDG_ENABLE_SSHD=1 to enable SSHD)
docker compose -f docker/docker-compose.yml up -d

# Run container end-to-end tests (docker exec -i, container SSHD, host-key rejection, and restore after docker restart)
DDG_DOCKER_IMAGE=ddg-host:latest \
  cargo test -p ddg-agents-transport --test docker_live -- --ignored --nocapture
```

## Pending manual verification

- Text selection rendering in the GUI, Korean IME composition, VoiceOver accessibility, and release-build frame timing still need manual verification on physical hardware.
