# Completion report: Cross-platform update system based on GitHub Releases

- **Date**: `2026-11-26` | **Official repository**: [`dotdotgod/DDG`](https://github.com/dotdotgod/DDG) (`main`, commit `846c450`)
- **Active plan**: [docs/plan/github-update-system/README.md](../../../../plan/github-update-system/README.md) · **Batch report**: [BATCH_T0_T6A.md](BATCH_T0_T6A.md)
- **Final status**: **`Phase 0–6A` (`T0-A`–`T6-A`), `GATE-01`, and live CI on all three platforms (`darwin-arm64`, `windows-x86_64`, `linux-x86_64`) passed.** The handoff explicitly leaves `GATE-02`–`GATE-05` (Ed25519, signing, notarization, and the first tagged release) and hands-on scenarios `US-01`–`US-03` on hold and `Unverified` until Apple Developer ID credentials are ready.

## 1. Implementation and verification results

### A. Completed scope (`T0-A`–`T6-A`, `GATE-01`, and live CI on three platforms)
- **Official distribution source confirmed (`GATE-01`)**: `DEFAULT_UPDATE_REPO = "dotdotgod/DDG"`; phase-one integrity mode is HTTPS + SHA-256 (`RELEASE_PUBKEYS = &[]`, with the `manifest.json.sig` Ed25519 slot already in place). Ran `git init -b main`, connected the public GitHub remote, and pushed.
- **Implementation across all crates (`T0-A`–`T5-B`)**:
  - `ddg-agents-proto` / `ddg-agents-os`: Protocol extensions (`HelloResult`/`HostHelloResult`, `PROTOCOL_INCOMPATIBLE`, OpenRPC synchronization) and POSIX + Windows OS abstraction (`BCryptGenRandom`, Named Pipe SID DACL/`GetNamedPipeClientProcessId`/`READ_CONTROL`+`SE_KERNEL_OBJECT`, `LockFileEx`, the second replacement with `.old.<nonce>` and garbage collection).
  - `ddg-agents-update`: 31 `UpdateErrorCode` values, four `ApplyOutcome` variants, five HTTPS:443 hosts, SHA-256, `manifest.json.sig`, Rust `zip`/`tar`, `update.lock` read-modify-write, dist garbage collection, five-part macOS `codesign -R`, `renamex_np`, and N-1 rollback.
  - `ddg-terminal-server` / `ddg-agents-host` / `ddg-agents-transport`: `DN-02` Core Detach, `SEC-D-01` two-phase direct handoff over an anonymous pipe (`--restore-tokens-pipe`), Windows ConPTY (`STARTF_USESTDHANDLES`) + JobObject, remote updates and manual rollback over `HostTransport::Ssh`, blocked in-place container updates (`A16`), and no regressions in `ContainerSsh` bootstrap.
  - `ddg-agents-cli` / `native/` / CI and packaging: Five `ddg update` subcommands (fixed `-H local`, five redaction categories), one GPUI `UpdateModal`, A17 immediate restart, A18 session-scoped dismissal, `.github/workflows/{ci,release}.yml`, `scripts/release/*`, `assets/macos/*`, and `docker/Dockerfile` (`release-binaries`).
- **Real-environment scenario verification (`T6-A`, [T6_A_REPORT.md](../../../../plan/github-update-system/verification/T6_A_REPORT.md))**: `US-04` (blocked updates against real Docker `ddg-agents-host:test`, with no regressions) **PASS**; `US-05` (real `codesign -R` rejected ad-hoc signing, PTY access to `host-admin.sock` returned `permission_denied`, zero token leaks, symlink TOCTOU blocked) **PASS**; `US-06` (fixed local target without `-H`, zero TCP, one JSON object, and `--skill`) **PASS**.

### B. Evidence from live GitHub Actions CI on three platforms (run [`45793163847`](https://github.com/dotdotgod/DDG/actions/runs/45793163847), commit `846c450`)

| Platform (runner) | Job ID | Duration | Test results (workspace + OpenRPC) | Clippy (`-D warnings`) | Binary smoke test |
|---|---|---|---|---|---|
| `darwin-arm64` (`macos-15`) | `139817028010` | `12m41s` | **305 passed, 0 failed, 1 ignored** | **PASS (0 warnings)** | `ddg-agents-native 0.1.0` (`--release`) |
| `windows-x86_64` (`windows-latest` MSVC) | `139817028038` | `22m13s` | **215 passed, 0 failed, 1 ignored** | **PASS (0 warnings)** | `ddg-agents-native 0.1.0` (`--release` + FXC shaders) |
| `linux-x86_64` (`Bookworm` container) | `139817027700` | `6m45s` | **241 passed, 0 failed, 1 ignored** | **PASS (0 warnings)** | `ddg 0.1.0`, `ddg-agents-host 0.1.0`, `ddg-terminal-server 0.1.0` |

> **Newly confirmed by live CI**: The actual `windows-latest` MSVC runner linked Zig 0.17.1 `ghostty-vt-static.lib` with `gpui = "=0.2.2"` in a `--release` build. All `#[cfg(windows)]` runtime unit tests passed: `BCryptGenRandom`, Named Pipe SID DACL+`GetNamedPipeClientProcessId`+`READ_CONTROL`/`SE_KERNEL_OBJECT`, `LockFileEx`, second replacement of a running `.exe` with `.old.<nonce>` and garbage collection, ConPTY+JobObject descendant process cleanup, and 59 native GPUI tests.

### C. Bugs found and fixed during live CI (commits `71e77ad`, `aea6d98`, `1cdd861`, and `846c450`)
1. **Windows ConPTY redirected stdio inheritance bug**: Applied `STARTF_USESTDHANDLES` (null handles, `bInheritHandles = false`) in `pty_windows.rs`. This fixed missing ConPTY output when the parent's stdio was redirected to a pipe or log, as in daemon and CI environments.
2. **Windows elevated-runner `TokenOwner` and Named Pipe security lookup**: In `windows.rs`/`fs.rs`/`ipc_windows.rs`, also allowed `TokenOwner`, used `READ_CONTROL` + `SE_KERNEL_OBJECT` to inspect the client pipe, checked for split ACEs from `SetSecurityInfo`, and made `rebind` wait for the kernel to release the pipe.
3. **macOS `Holder` startup grace period race and `flock` fork window**: Guaranteed a grace period of at least 5 seconds before the first `Core` connection (`generation == 0`) in `holder.rs`, raised the startup wait to 15 seconds in `connect.rs`, and added a retry for the fork window in `replace.rs`.
4. **Windows CRLF checkout, Linux Bookworm scope, and cross-platform Clippy**: Enforced LF in `.gitattributes`, normalized CRLF in `SKILL.md` and OpenRPC, aligned Linux CI with phase-one scope (three headless/CLI binaries), and eliminated the `openpty` warning in `pty.rs` and all Windows-specific Clippy warnings.

## 2. Unverified items and remaining scope

1. **`US-01`: Apple Developer ID signing, notarization, and `spctl` (unverified: awaiting Apple credentials and GATE-03/04)**: `EXPECTED_APPLE_TEAM_ID = "PLACEHOLDER_TEAM_ID"` remains in place. The actual Developer ID Application signing chain, `notarytool` notarization, CI `stapler validate`, and in-place replacement of an actually signed `.app` were not exercised.
2. **`US-02`: Windows desktop GUI and denial of access to another local account (unverified: awaiting hands-on Windows testing)**: The Windows MSVC build and 215 `#[cfg(windows)]` runtime unit tests passed in live CI. The interactive GPUI window, tray, and real two-account Named Pipe/ACL denial scenario were not tested.
3. **`US-03`: Real remote Linux `sshd` host and legacy `v0.1.0` binary upgrade (unverified: no real remote host available)**: The `ddg-agents-transport` SSH stub and protocol checks and the Bookworm `glibc ≤ 2.36` check passed. Zero-downtime replacement and rollback against `sshd` on a real remote Linux server were not tested.
4. **Phase-two production Ed25519 signing (`GATE-02`, optional transition)**: The system currently runs in phase-one SHA-256 mode (`RELEASE_PUBKEYS = &[]`).

## 3. Next steps once Apple Developer ID is ready

1. **`GATE-03`: Register GitHub Secrets** (`dotdotgod/DDG` Settings → Secrets and variables → Actions):
   - `APPLE_CERTIFICATE_P12_BASE64`, `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_TEAM_ID`, `APPLE_NOTARY_KEY_P8_BASE64`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID`
   - *(For phase-two Ed25519, `GATE-02`)*: Set secret `RELEASE_ED25519_PRIVATE_KEY` and variable `RELEASE_ED25519_KEY_ID`, and update `RELEASE_PUBKEYS` in code.
2. **`GATE-04`: Replace the Team ID**: Replace `EXPECTED_APPLE_TEAM_ID` in `crates/ddg-agents-update/src/macos.rs` with the real Apple Team ID, then commit and push.
3. **`GATE-05`: Create the first draft release**: `git tag v0.1.0 && git push origin v0.1.0` → the `Release` workflow signs and notarizes `darwin-arm64` and runs `stapler validate`, builds `linux-x86_64/aarch64` on Bookworm and builds `windows-x86_64`, and creates a draft containing `manifest.json` and `SHA256SUMS` → publish publicly after reviewing `US-01` and `US-02`.
