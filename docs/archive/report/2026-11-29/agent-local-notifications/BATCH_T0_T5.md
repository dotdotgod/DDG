# Agent local notifications — Implementation batch report (2026-11-29)

Scope: Implementation batch (`T0–T4` + `T5 automated gate`)\
Status: Partially complete

T0–T4 implementation, automated verification, and Neon review are complete. Hands-on testing on a physical Mac and cross-platform CI are pending. Neon accepted the revised implementation as technically conformant. That does not verify actual Notification Center display or establish release readiness.

## Implementation scope and changed files

At T0, Astra checked existing worktree differences against `2a3e854`, event, settings, and icon entry points, GPUI 0.2.2, and both macOS targets. One Sol session (`ses_01m8hd91bqjnhxdbpepbrfmm3n`, `run_generation=1`) implemented the tasks in order. These are **feature changes**, not the entire worktree. The patch was applied on top of existing `native/src/main.rs` changes without reverting concurrent changes in `crates/*`, `schema/*`, or other workers’ changes.

| Task | Files | Implementation result |
|---|---|---|
| T1 | `native/src/ui_scale.rs`, `native/src/config_watch.rs` | Saves only the toggle to the latest v2 settings under the lock. Existing zoom and pin writers preserve the new notification value. Verified reload behavior for invalid external changes and file deletion. |
| T2 | `native/src/notifications.rs` (new) | Distinguishes same-generation OSC evidence from seen and activity sequences. Chooses OS notification, toast, or no notification and separates OS copy from the in-app preview. |
| T3 | `native/src/platform_notify.rs`, `native/src/macos_notify.m` (both new), `native/build.rs`, `native/Cargo.toml`, `Cargo.lock` | Bundle and permission checks, OS response decoding, and a separate in-app sound path. The only lockfile change is one reference to existing `cc 1.11.3` for `ddg-agents-native`. |
| T4 | `native/src/main.rs`, `native/src/settings_modal.rs`, `native/src/icons.rs`, `assets/icons/bell.svg` (new), `native/README.md` | Desktop events and window visibility integration, Settings, toast click/dismiss/expiry, opening a tab or read-only Peek after generation validation, and headless GPUI tests. |

No design changes. [Requirements A1–A6/V1–V9](../../../../plan/agent-local-notifications/REQUIREMENTS.md) define the contract; the [test design](../../../../plan/agent-local-notifications/TESTS.md) gives expectations per test.

## T5 — Independent verification before the Neon review fix

Darwin arm64, Rust/Cargo 1.100.0, SDK 27.0, `MACOSX_DEPLOYMENT_TARGET=11.0`, and the existing universal Ghostty VT. DDG config, state, and runtime were isolated in temporary paths; schema regeneration was disabled.

| Command | Observed result |
|---|---|
| `cargo test --locked -p ddg-agents-native` | **184 passed / 0 failed / 0 ignored / 0 filtered out**. Ran 16 tests corresponding to U-01–08 and H-01–04, plus existing tests. |
| `cargo clippy --locked -p ddg-agents-native --all-targets -- -D warnings` | Exit 0 |
| `cargo test --locked --workspace` | Repository `target/`: **503 passed / 0 failed / 1 ignored** (32 test result summaries). The ignored live Docker/SSH test requires an image. |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | Exit 0. Only Cargo future compatibility notices for transitive dependencies `block` and `proc-macro-error2`. |
| `cargo build --locked --release -p ddg-agents-native` | Exit 0 |
| `./target/release/ddg-agents-native --version` / `./target/release/ddg-agents-native --check-vt` | `ddg-agents-native 0.1.0` / `libghostty-vt initialized` |
| `otool -L ./target/release/ddg-agents-native` | All 19/19 direct dependencies under `/System/Library/Frameworks` or `/usr/lib`, including UserNotifications, AppKit, and Foundation. Zero under either `/opt/homebrew` or `/usr/local`. |

The initial workspace run in a `/tmp` build tree had one failure: `ut_term_03_probes_holder_path_without_running_candidates` (`crates/ddg-terminal-server/tests/integration.rs:200`: `holder socket did not appear`). Running it in isolation with `cargo test --locked -p ddg-terminal-server --test integration ut_term_03_probes_holder_path_without_running_candidates -- --exact --nocapture` printed `--bin-path must name a canonical executable file`. In the repository’s `target/`, the same test passed 1/1, then the full run passed 503/503. No test or host code was changed for this.

### Intel cross-build and unsigned packaging for both architectures

`rustup target list --installed` confirmed `x86_64-apple-darwin`. Each command below exited 0. The Intel binary also had all 19/19 direct dependencies in system paths per `otool -L`. The two dry runs checked thin Mach-O architecture and dependencies and produced unsigned ZIPs; they did not request actual permission.

```sh
cargo clippy --locked --workspace --lib --bins --target x86_64-apple-darwin -- -D warnings
cargo build --locked --release --bins --target x86_64-apple-darwin
otool -L target/x86_64-apple-darwin/release/ddg-agents-native
cargo build --locked --release --bins
T=/tmp/astra-notif-t5.48phvF
scripts/release/package-macos.sh --platform darwin-arm64 --bin-dir target/release --version 0.0.0-ci --out-dir "$T/dist" --unsigned-dry-run
scripts/release/package-macos.sh --platform darwin-x86_64 --bin-dir target/x86_64-apple-darwin/release --version 0.0.0-ci --out-dir "$T/dist" --unsigned-dry-run
```

## Neon independent review — One fix and final acceptance

From the implementation diff and logs, Neon found that **clicking a toast for an expired target showed a notice but left the card visible**. Sol changed `native/src/main.rs` to dismiss only the clicked card before calling the existing navigation and validation function, provided the current token matches and no installation is in progress. H-02 removes the target via actual `CatalogUpdated`, clicks the card, and checks **card dismissal, notice display, and unchanged host, room, and tab selection**. In isolation, H-02 failed once before the fix and passed once afterward.

**After the fix**, Astra independently reran:

- `cargo test --locked -p ddg-agents-native`: **184 passed / 0 failed / 0 ignored / 0 filtered out**, including revised H-02.
- `cargo clippy --locked -p ddg-agents-native --all-targets -- -D warnings`, `cargo build --locked --release -p ddg-agents-native`, and `git diff --check`: each exited 0.
- `./target/release/ddg-agents-native --version` → `ddg-agents-native 0.1.0`; `./target/release/ddg-agents-native --check-vt` → `libghostty-vt initialized`.
- `otool -L ./target/release/ddg-agents-native`: 19/19 system paths and zero local package manager paths. Full workspace, Intel, and packaging checks were not rerun after this fix.

Local evidence in `/tmp/astra-notif-t5.48phvF/`: `main-since-t0.diff`, `repo-workspace.log`, `intel-{build,otool,package}.log`, `neon-fix.diff`, and `final-{native,clippy,build,smoke}.log`. Sol was closed only after Neon checked the fix diff and post-fix evidence and accepted them. Temporary logs and unsigned ZIPs are not release artifacts.

## Remaining gates and next steps

- **Hands-on testing on a physical Mac: NOT RUN / Unverified.** Follow [test design §4](../../../../plan/agent-local-notifications/TESTS.md) with an approved signed app and isolated session. Observe allow, deny, and re-enable flows; actual banners, sound, and lock-screen copy; click-to-restore from minimized, hidden, and another Space; and unbundled behavior. A fake sink or Intel cross-build does not establish any of these.
- **Windows/Linux CI: NOT RUN / Unverified.** Run Windows native and Linux headless CI separately and record actual results.
- **Developer ID signing and notarization: Not approved / NOT RUN.** Commit, merge to `main`, push, tag, release, and deployment were neither approved nor performed. Leave the plan active; unverified gates prevent overall completion.
