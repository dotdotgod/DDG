# DDG Agents Handoff

## Goal and Current Baseline

DDG Agents is a native-terminal-based orchestrator for bots and teams that uses existing agent runners such as Pi, Claude Code, and Codex. The current priority is running the app in development on macOS arm64, and **Rust GPUI is the only app path**. Restoring Tauri/WebView/Vite is out of scope. The working directory used for this handoff was not a Git repository.

## Completed: D1–D7 (`ddg-terminal-server` · `ddg-host` · `ddg-agents-transport` · `native/` · `docker/`)

The components and host contracts introduced in D1–D7 are listed below. See the [native development guide](../native/README.md) for build and run instructions.

- **`crates/ddg-agents-proto`**: Four types of 9-byte binary frames (`DATA`/`CREDIT`/`CLOSE`/`RESIZE`), JSON-RPC 2.0, `pty.*`/`host.*`/`ext.*` contracts, and automatic OpenRPC 1.3 schema generation ([schema/ddg-terminal-server.openrpc.json](../schema/ddg-terminal-server.openrpc.json), [schema/ddg-agents-host.openrpc.json](../schema/ddg-agents-host.openrpc.json)).
- **`crates/ddg-agents-vt`**: Ghostty VT 1.0.1 C ABI wrapper (`Vt::paint()`, `continuation`, `snapshot`/`from_snapshot`, `write_until_ground`, and `Relay` query filtering and mode-2048 blocking).
- **`crates/ddg-terminal-server`**: Minimal single-host terminal server (`holder`, `core`, `connect`, `health`). Holder + Core 3-Tier architecture (preserves the PID and recovers the tail if Core is killed by `SIGKILL`), 256 KiB initial credit / 4 MiB repaint resync, a single controller (`control_epoch`), and seven `pty.*` RPCs.
- **`crates/ddg-agents-host`**: Standard single-host entry point (`serve`, `connect`, `health`). Direct local `terminal.sock` connection; atomic writes to `catalog.json` and preservation of corrupt files as `.corrupt.<ts>`; 16-room/tab limit and empty room cleanup; agent runner (`DefaultShell`/`Command`) launches in the space (`space_cwd`); list restoration as `stopped_after_reboot` after reboot (no automatic reruns); binary stream passthrough without parsing over a separate `terminal.sock` connection per client and relay of `host.tab_control_changed`; and a sandboxed backend plugin host (`plugin_host.rs`, `ext.<name>.*`, enforced `capabilities`, crash isolation) with `examples/demo_plugin.py`.
- **`crates/ddg-agents-transport`**: Client-side multi-host transport library (automatic startup for local Unix socket connections, remote OpenSSH with `StrictHostKeyChecking=yes` and distinct `HostKeyMismatch`/`AuthRequired` errors, injection prevention for `docker exec -i`, container SSHD, `host_id` pinning, no input queuing while disconnected, and automatic `CREDIT` return).
- **`native/` (`ddg-native`)**: Removed direct PTY ownership (`native/src/pty.rs`) and connected to `ddg-agents-transport` through `native/src/host_bridge.rs`. Host selection dropdown (`~/.config/ddg/hosts.json`), banners for connection status and host key mismatch, inline read-only status, focus-driven control in normal panes, Background Peek, and Plugin TUI Overlays, `[Start New Session]` after reboot, detach on window close/`⌘+Q`, and immediate, modal-free termination on tab `×` or `⌘+W` / `Ctrl+W` and Background Peek **End session**. On capable hosts, Native closes a running non-plugin session and eligible running same-host hidden background descendants via `host.tab_close_cascade`; traversal stops at promoted, plugin-owned, remote, stopped, or busy sessions. Native attempts the RPC without a capability flag. If an older host explicitly reports that the method is unsupported, Native rechecks the live catalog and closes only the selected session, without an upgrade prompt. Children remain running in Peek. Legacy single close has no wire generation guard. Update Native before or alongside the host to avoid the refusal notice in older Native builds. Background Peek’s **Close preview** and `⌘W` / `Ctrl+W` only detach; Plugin TUI Overlays detach with **Detach (⇧Esc)** or `Ctrl-]`. Native focus can preempt CLI control, which does not return automatically. Blur keeps the lease but stops input and live resize. Existing shortcuts (`⌘/Ctrl+N/T/W`, `0`–`9`, `Shift+[`/`]`, `Ctrl(+Shift)+Tab`) and the room name modal were retained.
- **`docker/`**: Minimal three-stage non-root base image (`Dockerfile`, `entrypoint.sh`, `sshd_config`, `docker-compose.yml`, `examples/Dockerfile.pi`). Static build of `libghostty-vt 1.0.1` with Zig 0.17.1 (SHA256 verification), Rust release binaries, `tini`, a non-root `ddg` user, and optional hardened `sshd` (`DDG_ENABLE_SSHD=1`).

## Build and Verification

Set up the Ghostty environment as described in the [development guide](../native/README.md) and run these commands from the project root. Environment used on this machine: `CARGO_HOME=/tmp/ddg-cargo`, `RUSTUP_HOME=/tmp/ddg-rustup`, `PATH=/tmp/ddg-cargo/bin:$PATH`, `GHOSTTY_VT_LIB_DIR=/tmp/ddg-vt.t10r26/ghostty-vt.xcframework/macos-arm64_x86_64`.

```sh
cargo build -p ddg-terminal-server -p ddg-agents-host
cargo test --workspace
cargo run -p ddg-agents-native -- --check-vt
```

- **Verification results (2026-11-25)**:
  - `cargo check --workspace`: 0 warnings
  - `cargo test --workspace`: all 32 passed (`ddg-agents-proto` 5, `ddg-agents-vt` 9, `ddg-terminal-server` 6 [including real PTYs and recovery from Core `SIGKILL`], `ddg-host` 5 [including multiple clients, reboot restoration, and plugin sandboxing/crash isolation], `ddg-agents-transport` 5, `ddg-native` 2)
  - `cargo run -p ddg-agents-native -- --check-vt`: passed with `libghostty-vt initialized`
  - Live Docker E2E (`crates/ddg-agents-transport/tests/docker_live.rs`): Built the Linux arm64 image (`80.2MB` compressed). All checks passed: control handoff between multiple clients over `docker exec -i` and PID preservation across detach/reattach; reproduction of `first_paint` over container SSHD and blocking on `HostKeyMismatch`/`AuthRequired`; and host key persistence, `StoppedAfterReboot`, and `tab_restart` after `docker restart`.
  - Verified that no background processes, temporary containers, or temporary volumes remained.
- **Pending manual checks in the running app**: Korean IME in the GUI window (including the name modal), text selection rendering, VoiceOver accessibility, and frame timing in a release build.

## Next Steps

- **Separate bots from agent runners**: `ddg-host` can already use `ExecutorSpec::Command` to launch any runner (such as Pi) in a space (`space_cwd`). Its `ext.<name>.*` plugin protocol is ready to support bot and team orchestration extensions. Next, add a Pi runner adapter, bot roles, skills and input/output contracts, and sequential and looping team workflows to `ddg-host` or a dedicated backend plugin.
- The in-house GPUI app (`native/`) and the `ddg-terminal-server` + `ddg-host` stack are the baseline implementation.
