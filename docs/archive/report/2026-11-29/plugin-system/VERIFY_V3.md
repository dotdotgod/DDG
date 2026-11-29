# Plugin system `V3/S3` remote SSH verification report

[Report index](README.md) · [Implementation batch report](BATCH_I1_I10.md) · [Active plan](../../../../plan/plugin-system/README.md)

- **Date:** 2026-11-29
- **Target host:** `dotdot-embedding` (`Ubuntu Linux x86_64`, `glibc 2.43`, pinned `host_id: e0328c023add97f711d9019b9d1ace84`)
- **Verdict:** **`V3/S3` PASS (manually placed plugin, pinned OpenSSH `plugin-admin`, tokenless TUI, restart blocked after revocation, and no-write controls)** · **Public GitHub Release `ddg plugin install` over the live network was `NOT RUN` by agreement** · **`V2/S2` live macOS window verification is in progress**

---

## 1. Controls for blocking writes (`PASS`)

| Target | Command summary | Observed result |
|---|---|---|
| Docker container (`compassionate_wright`) | `ddg --json plugin reload/install -H compassionate_wright` | `rc=1`, `container_plugin_install_unsupported` ("manage container plugins in the image, not in place"), zero remote writes |
| Multiple hosts (`-H all`) | `ddg --json plugin reload demo -H all` | `rc=1`, `multi_host_write_unsupported` ("plugin management requires exactly one host"), zero remote writes |
| Older `0.1.0` remote host (`dotdot-embedding` before deployment) | `ddg --json plugin reload demo -H dotdot-embedding` | `rc=1`, failed closed (`unavailable`), zero remote writes |

---

## 2. Linux `x86_64` deployment and `plugin-admin inspect-readonly` verification (`PASS`)

- Built `ddg-agents-host` (7.4 MB) and `ddg-terminal-server` (4.0 MB) with `docker buildx build -f docker/Dockerfile --platform linux/amd64 --target binaries` and atomically replaced them in `dotdot-embedding:~/.local/bin/`. The old binaries were retained as `.bak.20261129` backups. At the user's request, the new plugin-capable binaries remained in place after verification.
- **Live SSH `plugin-admin inspect-readonly` results:**
  1. Matching pinned `expected_host_id` (`e0328c023add97f711d9019b9d1ace84`): `rc=0`, `{"host_id":"e0328c023add97f711d9019b9d1ace84","old_state":{"kind":"absent"}}`.
  2. Mismatched `expected_host_id` (`0000...0000`): `rc=1`, `host_id_mismatch` (`-32005`).
  3. Stopped daemon with missing state directory (`/tmp/ddg-r4-stopped`, R4): `rc=1`, `host_not_running` (`-32004`), `dir_exists=NO` (zero daemon autostarts and zero directory creations).

---

## 3. Bug found in the live environment and its fix (`V3-FIX-1`, included in commit `370a81d`)

- **Defect:** `crates/ddg-agents-transport/src/remote_plugin.rs::PinnedPluginSsh::helper()` invoked `ddg-agents-host plugin-admin` without adding `$HOME/.local/bin` to `PATH` in noninteractive OpenSSH, so standard Linux SSH hosts such as Ubuntu returned `rc=127` (`command not found`).
- **Fix (Pi Astra `high` → Pi Sol `medium` → Neon review approval):**
  - `crates/ddg-agents-transport/src/remote_plugin.rs`: Matched the `dial.rs::REMOTE_CONNECT_COMMAND` pattern with `sh -c 'PATH="$HOME/.local/bin:$PATH"; p=$(command -v ddg-agents-host 2>/dev/null) || p="$HOME/.local/bin/ddg-agents-host"; [ -x "$p" ] || { echo "DDG_HOST_NOT_INSTALLED" >&2; exit 127; }; exec "$p" plugin-admin {operation} --expected-host-id {id}'` and classified the exact marker line `DDG_HOST_NOT_INSTALLED` as `DialErrorKind::HostNotInstalled`.
  - `crates/ddg-agents-cli/tests/support/plugin_release.rs`, `crates/ddg-agents-cli/tests/cli_e2e.rs`: Updated the expected mock SSH command literals while retaining checks for security flags, no uploads, and no directory creation.
- **Automated regression reruns:**
  - `cargo test --locked --offline -p ddg-agents-transport`: **62 passed / 0 failed / 1 ignored** (Docker live)
  - `cargo test --locked --offline -p ddg-agents-cli`: **66 passed / 0 failed** (43 unit + 19 `cli_e2e` + 4 `update_cli`)
  - `cargo build --locked --offline -p ddg-agents-cli --bin ddg`: **exit 0**

---

## 4. `V3/S3` remote manual plugin lifecycle, isolation, and revocation verification (`PASS`)

Target: remote `~/.config/ddg/plugins/v3_demo` (`plugin.toml`, `protocol_version = 2`, `ext.v3_demo.echo` and the `v3_tab` TUI action).

1. **Unapproved state (`plugin ls -H dotdot-embedding`):** `status: "unapproved"`, remote backend PID `0`.
2. **Noninteractive approval blocked:** Non-TTY `ddg --json plugin trust v3_demo -H dotdot-embedding` → `rc=1`, `approval_required`, PID `0`.
3. **PTY approval declined (`n`):** The prompt displayed Target Host (`dotdot-embedding`), the pinned `host_id`, the full 64-hex-digit `Package tree SHA256: da826a7bceaf9cfd9076d3239b0376e743725f4d05dc33109ddcdf05d219c020`, and a same-UID OS warning. Entering `n` returned `rc=1`, `approval_rejected`, remote PID `0`, and `0` remaining `staging` entries.
4. **PTY approval (`y`) and remote call:** `rc=0`, `{"ok":true}`, `manual_snapshot` state `running` (`action_rev: 1`), `ddg --json plugin call ext.v3_demo.echo --params '{"text":"remote-ssh-ok"}' -H dotdot-embedding` → `{"echo":"remote-ssh-ok","pid":2463997,"ver":"v1"}`.
5. **PTY reload (`reload`):** `rc=0`, `{"ok":true}`; the next call returned the new PID `2464208`.
6. **Remote `link` blocked:** `ddg --json plugin link /tmp -H dotdot-embedding` → `rc=1`, `host_security_blocked` ("plugin link and unlink are local only").
7. **Remote TUI token isolation (`NoSessionBridge`):** Ran `v3_tab` via `host.plugin_action_run` (`ses_01m8kawnctsy080e97799h7792`, PID `2466032`, persisted `plugin_origin: action_tui`). Inspection of the remote TUI child environment confirmed **zero** leaks among the seven bridge/session authentication variables (`DDG_SESSION_TOKEN`, `DDG_SESSION_ID`, `DDG_ROOM_ID`, `DDG_HOST_ID`, `DDG_HOST_SOCK`, `DDG_TERMINAL_SOCK`, `DDG_ADMIN_SOCK`).
8. **PTY revocation (`revoke`) and restart blocked after revocation:** `ddg plugin revoke v3_demo -H dotdot-embedding` → `rc=0`; the remote backend exited immediately. Then `ddg --json session restart ses_01m8kawnctsy080e97799h7792 -H dotdot-embedding` → `rc=1`, `{"error":{"code":"plugin_revoked","message":"plugin_revoked"}}`. The remote TUI spawn count increased by **zero** (still one total). A direct tokenless `host.session_restart` call was also blocked with `token_invalid`.
9. **Cleanup and final state:** Closed the test tab, ran `ddg plugin uninstall v3_demo -H dotdot-embedding` (`rc=0`), deleted `~/.config/ddg/plugins/v3_demo` and `/tmp/v3_demo_tui_spawns.log`, and confirmed `0` remote `staging` entries, `plugin ls` returned `[]`, `room ls` returned `[]`, and `machine test dotdot-embedding` succeeded (`host_id: e0328c023add97f711d9019b9d1ace84`, `826ms`). Deleted local `/tmp/ddg-linux-amd64`.

---

## 5. Unverified and in-progress checks

- **`V2/S2` live macOS GPUI window verification:** The isolated stack (`/tmp/ddg-v2-s2`) is running, awaiting five manual checks by the user (`IN PROGRESS`).
- **Public GitHub Release `ddg plugin install <owner>/<repo>@<tag>` over the live network:** **`NOT RUN`** by agreement (verified only against local HTTP fixture `UT-07`).
- **Live Windows (`ConPTY` / DACL) and mobile tests:** **`NOT RUN`**.
- **Remote `git push` / public release:** Not performed.
