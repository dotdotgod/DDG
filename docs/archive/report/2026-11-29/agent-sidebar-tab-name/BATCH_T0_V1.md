# Agents sidebar tab aliases — T0–T5 implementation and V1 integration verification (2026-11-29)

**G1, G2, and G3 Neon technical/design review PASS (zero defects each). V1 integration build exit 0; tests: 442 passed / 0 failed / 1 ignored, exit 0.** Astra ran the automated V1 verification. Live-window and OS notification checks are still pending, so the [plan](../../../../plan/agent-sidebar-tab-name/README.md) remains active. This is not a final completion or deployment report.

## Behavior and migration

An Agents row shows `rules-sol · Workspace` when there is an alias and `Workspace` otherwise. The alias and the process-updated live title (`--title`) are independent. The alias is display-only; it does not determine tab selection, Peek, lineage, or permissions.

Starting with the release that introduces `tab_create_name_v1`, `ddg run pi --new-room --name lab` names the **tab** `lab`. To name **only the room** as before, use `ddg run pi --new-room --room-name lab`. To name both, add `--name first-tab`. `ddg room create --name` and `ddg session move --new-room [name]` are unchanged. No release tag was specified. Older Native builds can expose aliases from newer hosts on the lock screen, so update Native before or alongside the host.

## Evidence by batch

Baseline HEAD: `2a3e854ff1e88c9c5940ed0de84897f37649d4d3`. The file lists and diffs below are relative to the **working tree immediately before each batch**, not the entire WIP relative to HEAD.

| Stage | Implementation and verification results | Verdict / local evidence |
|---|---|---|
| T0 | 52 modified files, 37 untracked, none staged. Checked create structs and literal locations, existing fit/notification WIP, both schemas, and the lockfile hash. No implementation source was written. | Baseline captured · `/private/tmp/ddg-name-g1.rcWY1l/{status,manifest,calls}` |
| G1: T1 ∥ T2 | Optional `name` on both create RPCs, with capability negotiation on the same connection. Explicit names, including empty strings, are not sent to older hosts; unnamed requests omit the field. Both embedded manuals document CLI migration and mixed-version caveats. Proto: 48 passed; transport library: 53 passed. | Neon PASS · `/private/tmp/ddg-name-g1.rcWY1l/g1.diff` |
| G2: T3 ∥ T4 | The host authorizes the raw non-null name before consulting the cache or sanitizing it. Verified plugin and remote relay restrictions, the direct same-host bridge, and catalog sanitization. Native uses one normalized alias for the row, tooltip, top tab bar, and Peek. The only OS notification change is removal of the free-form alias fallback. Host: 77 passed. Native filters passed: agent_list 15, tab_rename 6, notifications 8, peek 6. | Neon PASS · `/private/tmp/ddg-name-g2.3J7XJ7/g2.diff` |
| G3: T5 | Only one task was ready, so one Sol owned the parser, execution path, and end-to-end tests. A real isolated PTY verified the four new-room combinations (room only, tab only, both, title + room), placement and parent lineage, and both name fields. Named requests with invalid tokens fail without creating anything; unnamed requests with invalid tokens keep the existing fallback; revoked tokens propagate the existing error. Help and manuals agree; CLI: 53 passed. | Neon PASS · `/private/tmp/ddg-name-g3.BpwwVB/g3.diff` |

Astra's independent G1–G3 logs are in `astra/` (G1 and G3) or `astra-*.log` (G2) under the same evidence root as each diff above. An existing short-lived BG preset test failed once during G3 but passed on rerun, on the final independent run, and in V1. The T5 session was closed after matching its creation record against the current ID and generation (1). Before V1, all five Sol sessions created for this plan were confirmed closed.

## Implementation files changed — 25 (6 + 15 + 4)

This C1 report and the two indexes are not included in the implementation file count.

| Batch | File (relative to the repository root) |
|---|---|
| G1/T1 | `crates/ddg-agents-proto/src/host.rs` |
| G1/T1 | `crates/ddg-agents-proto/src/openrpc.rs` |
| G1/T1 | `crates/ddg-agents-transport/src/client.rs` |
| G1/T1 | `schema/ddg-agents-host.openrpc.json` |
| G1/T2 | `crates/ddg-agents-cli/src/SKILL.md` |
| G1/T2 | `crates/ddg-agents-host/src/SKILL.md` |
| G2/T3 | `crates/ddg-agents-host/src/catalog_store.rs` |
| G2/T3 | `crates/ddg-agents-host/src/cli.rs` |
| G2/T3 | `crates/ddg-agents-host/src/cli/tests.rs` |
| G2/T3 | `crates/ddg-agents-host/src/host_service.rs` |
| G2/T3 | `crates/ddg-agents-host/src/host_service/tests.rs` |
| G2/T3 | `crates/ddg-agents-host/src/hub.rs` |
| G2/T3 | `crates/ddg-agents-host/src/hub/tests.rs` |
| G2/T3 | `crates/ddg-agents-host/src/server.rs` |
| G2/T3 | `crates/ddg-agents-host/tests/bridge_cli_e2e.rs` |
| G2/T3 | `crates/ddg-agents-host/tests/hub_relay_cross_host.rs` |
| G2/T3 | `crates/ddg-agents-host/tests/operator_tab_rpc.rs` |
| G2/T4 | `native/src/agent_list.rs` |
| G2/T4 | `native/src/host_bridge.rs` |
| G2/T4 | `native/src/main.rs` |
| G2/T4 | `native/src/notifications.rs` |
| G3/T5 | `crates/ddg-agents-cli/src/args.rs` |
| G3/T5 | `crates/ddg-agents-cli/src/run.rs` |
| G3/T5 | `crates/ddg-agents-cli/src/session.rs` |
| G3/T5 | `crates/ddg-agents-cli/tests/cli_e2e.rs` |

## V1 — Integration gate

Local macOS, Cargo/rustc 1.100.0. From the repository root, used `PATH="$HOME/.cargo/bin:$PATH"`, `CARGO_TARGET_DIR="$PWD/target"`, and `GHOSTTY_VT_LIB_DIR=/tmp/ddg-vt.t10r26/ghostty-vt.xcframework/macos-arm64_x86_64`. Unset `DDG_UPDATE_SCHEMA` and the live DDG session/socket environment variables. Once the build completed, tests started in the same target directory. No code, configuration, or schema changes and no test retries.

| Stage (UTC) | Command | exit | Full stdout/stderr |
|---|---|---:|---|
| Build 03:59:09–03:59:30 | `cargo build --locked -p ddg-terminal-server -p ddg-agents-host -p ddg-agents-cli -p ddg-agents-native` | 0 | `/private/tmp/ddg-name-v1/build.log` |
| Tests 03:59:39–04:00:56 | `cargo test --locked -p ddg-agents-proto -p ddg-agents-transport -p ddg-agents-host -p ddg-agents-cli -p ddg-agents-native` | 0 | `/private/tmp/ddg-name-v1/test.log` |

| crate | passed | failed | ignored |
|---|---:|---:|---:|
| `ddg-agents-proto` | 48 | 0 | 0 |
| `ddg-agents-transport` | 56 | 0 | 1 |
| `ddg-agents-host` | 77 | 0 | 0 |
| `ddg-agents-cli` | 53 | 0 | 0 |
| `ddg-agents-native` | 208 | 0 | 0 |
| **Total** | **442** | **0** | **1** |

The transport test `live_docker_exec_sshd_control_takeover_and_restart_restore` is an existing opt-in test that needs the `ddg-agents-host:test` Docker image. The default command leaves it ignored, and it is not included in the pass count. `ddg-terminal-server` is a real sibling binary used in the build and integration tests; it was not counted as a separate package test target. Original exit codes and totals: `/private/tmp/ddg-name-v1/{build.exit,test.exit,counts.txt}`.

The bytes of all 25 V1 input files matched the final hashes of their Neon-accepted batches. The list and SHA-256 hashes of all tracked and nonignored untracked files, as well as the staged diff, were unchanged before and after the build and tests. Protected files checked against T0 before writing the C1 documents:

| File | V1 SHA-256 (same as T0) |
|---|---|
| `Cargo.lock` | `cf0e11317db2aecbe26ccbf8cc5aa94486bb87427fc7e12b820689fae972c7c8` |
| `schema/ddg-terminal-server.openrpc.json` | `4032bfcfc8fcdb4c69b97b4572d4c4543baeb4f871e048116a1ef98b42231650` |

## Remaining gates

- **V2 = NOT RUN (manual macOS GUI & OS notification check pending).** Headless verification does not establish how text actually truncates or whether sibling tabs are distinguishable at narrow widths, nor how notifications appear in macOS Notification Center or on the lock screen. An authorized tester must observe and record the [live test scenarios](../../../../plan/agent-sidebar-tab-name/TASKS.md) in an isolated environment.
- **C1 is a partial report only.** No `FINAL.md` was written and the active plan was not archived before live observation. Promotion to a new room is a separate RPC from tab creation. On failure, check the existing ID. Code inspection confirmed that the path does not recreate or close the tab automatically, but no promotion failure was deliberately injected.
- **C2 = NOT RUN (commit/merge/push unapproved).** Installation and deployment also did not take place. This report does not substitute for V2 or integration/release approval.
