# Final execution report · Previous/next room shortcut

**2026-11-28 | Result:** T0 preflight, T1 implementation and independent review, and T2-A macOS live verification complete. The user accepted one deviation during Korean IME composition. **T2-B Windows/Linux live verification: `Unverified`.** T3 archiving does not authorize integration. **No commit or merge to `main` or remote push was approved or performed.**

[Archived plan](../../../plan/room-switch-shortcut/README.md) · [Tasks and approval conditions](../../../plan/room-switch-shortcut/TASKS.md) · [Original planning report](PLANNING.md) · [Report index](README.md)

## Executed scope and evidence

Base: local `main` at `87c816640872bdaf3dde34c501472e4d449cf5c2`. **That SHA alone is not the reviewed version.** Before T0: 52 modified tracked paths, 12 untracked entries per default status. Compare **T1-only diffs** to the T0 file snapshot, not HEAD.

| Phase | Evidence and verdict |
|---|---|
| T0 · Astra | Checked Sol auth, the Darwin arm64 Ghostty VT library, key handling just after `ResetNotice` and before `tab_action`, root focus, catalog and IME input targets, and the README table. Preserved existing changes and baseline file hashes. **PASS**. |
| T1 · Sol TDD | `native/src/main.rs` **+912/−0** (789 lines of tests and fixtures); `native/README.md` **+5/−0** (key table and click fallback). No existing tests removed or weakened. First confirmed a harness compile error, then four actual failures in switch and consumption assertions. Moved an assertion that inspected the new input handler after paint to just after dispatch; also confirmed a commit from the old handler reached neither input sink. |
| T1 · Neon independent review | Only two files changed vs. the T0 snapshot. Verified diffs and actual logs for A1–A5, DN-1, and UT-1–UT-5 (six new tests). Covered key conflicts, machine/room ordering and invalid candidates, both input paths and consumption, excluded contexts and stale IME/paste, save failures, and resubscription. **PASS**. |
| Final automated verification | `cargo test --locked -p ddg-agents-native`: **101 passed**, 0 failed or ignored, exit 0. `cargo build -p ddg-terminal-server -p ddg-agents-host`: exit 0. `cargo test --workspace`: **371 top-level passed**, 0 failed, 1 existing ignored, exit 0 (excluding duplicate output from a self-rerunning test). |
| Existing test not run | `live_docker_exec_sshd_control_takeover_and_restart_restore` is an existing ignored test that needs the `ddg-agents-host:test` image; it was not enabled separately. H1’s use of Docker does not show that this test passed. |

Plan: T0 → independent T1 review → H1/H2 in separate environments on the same reviewed version. H1 injected events into the actual process; H2 lacked an environment and was not run. T3 checked docs against the logs and results without rerunning tests.

## Platform observations and user decisions

H1 ran in an isolated macOS arm64 Aqua app (`ddg-agents-native` SHA-256 `dce42bad442a5f388e5e9a55f100eb6b8b564519c4d22e829b1f2da671ee97bd`), with separate config/state/run paths and sockets, two dedicated containers, and a host with a mismatched key. CGEvent injection exercised the real ABC and Korean Dubeolsik input methods; observations covered seven raw/no-echo PTYs, the screen, and the actual `ui.json`.

| Scenario | Result |
|---|---|
| H1-1 / H1-2 | **PASS.** `B(BRight) → C(Tab1) → D(Readonly) → A(Tab2)` and reverse traversal. Disconnected and host-key-mismatch machines were excluded. From disconnected cached X, next was C and previous was B. Ordinary input appeared only in the expected PTY. |
| H1-3 / H1-4 | **PASS.** The target machine and Rooms section expanded, and `section:rooms` was removed from `ui.json`. In Control and Readonly, single presses and held repeats (four each forward/reverse) produced **0 shortcut-derived bytes** across seven PTYs. Readonly also blocked ordinary input. |
| H1-5 ①, ③–⑥ / H1-6 | **PASS.** Dubeolsik switched rooms when not composing. The room stayed unchanged during valid paste confirmation, AgentList, Peek, Launcher, and Settings modals. Existing tab and split-focus keys worked. `Option+[` alone went through as existing terminal input without switching rooms. |
| H1-5 ② | **Different from the original expectation; accepted by the user (2026-11-28, option 1).** With Dubeolsik composing, pressing `⌘+Option+]` runs AppKit’s `[inputContext handleEvent:]` before `Desktop::key` in GPUI 0.2.2’s macOS `platform/mac/window.rs:1696–1734`. The IME **commits to source PTY `local_A2`**, clears `marked`, then the room switches. Zero input bytes reached the destination and zero bytes came from the shortcut. This matches existing `⌘+Shift+[` tab switching. **It does not establish that the underline stays or that the room stays unchanged.** It also differs from UT-4, which delegates to the existing input method when the app still has marked text. The decision was to record this behavior without changing platform key handling. |
| H2 · Windows/Linux | **`Unverified` (accepted by the user on 2026-11-28).** With no Windows or X11/Wayland GUI, the team could not check real delivery of `Ctrl+Left Alt+[`/`]`, OS/WM interception, AltGr character input, or `Ctrl+]` detach after `ddg session attach` in the DDG window (room unchanged, prompt restored, session alive). UT-1’s non-Mac matcher pass is not live evidence. Click the sidebar if the keystroke is not delivered. |

After live testing, dedicated processes, containers, and temp directories were cleaned up; the input method and clipboard were restored. Original evidence in session scratch (`326b8a1f-7642-4609-8648-51a30d463fd4`): `t0_report.md`, `t1_handoff.md`, `t1_test_logs.txt`, `t1_main.diff`, `t1_readme.diff`, `neon_t1_review.md`, and `t2a_h1_live_report.md`.

## Approval request: What to integrate and where

1. **Scope:** Product changes are only the two T1 diffs above. For docs, move the six feature plan files from `docs/plan/room-switch-shortcut/` to `docs/archive/plan/room-switch-shortcut/` and include only the three reports and the associated active and archive index entries. Retain `PLANNING.md` as a historical report; only the six moved links’ destinations were updated. Do not force-add ignored archives.
2. **Target and method (proposed, not performed):** After explicit approval and permission checks, isolate both T1 patches against the baseline snapshot in a separate clean worktree. **Concurrent work after T1 changed `native/src/main.rs` further, and the README no longer matches the T1 hash. Do not commit current files wholesale or their full diff against HEAD.** Review only the relevant shared index paragraphs. If uncommitted baseline code is needed or a conflict occurs, stop and reevaluate dependencies. Do not include unrelated work. Review the isolated diff and repeat T1 verification; rerun affected H1 checks if behavior changes. Proposed: one approved squash commit into **local `main`**. Without approval, keep only review materials.
3. **Separate remote decision:** Destination: `origin` = `git@github.com:dotdotgod/DDG.git`, `refs/heads/main`. Local `main` integration approval does not authorize a remote update. Use a normal push only if the remote, branch, and push permission are explicitly approved and a fast-forward is possible. If the baseline changed, review first.
4. **Recovery:** Before integration, stop work on the isolated copy only and preserve the existing dirty tree. After integration, if a problem appears, undo that single commit with `git revert <통합 SHA>` (the integration SHA) and verify. Update the shared remote only through a separately approved normal push. Copies already fetched or deployed cannot be recalled. No force push, reset, or history rewrite.

### Proposed commit message (fill in the actual approved scope after approval and verification)

```text
feat(native): switch to the previous or next room with the keyboard

A1: Change only the room in view, not session placement or order, preserving
existing tabs, splits, and zoom.
A2: Cycle both ways through configured machine order × catalog room order
without stopping at machine boundaries or the ends.
A3: Expand Rooms and the target machine only on an actual switch, so collapsed
rows can be visited.
A4: Limit this to the active window, root focus, and normal terminal context
rather than a global hook or requiring PTY control.
Readonly can switch too; leave forms, modals, Peek, AgentList, and valid
paste/marked input alone.
Use only Cmd+Option on macOS and Ctrl+Alt on Windows/Linux with bracket keys.
A5: Skip disconnected cached rooms where work is not possible.
DN-1: Connected alone can attach to an old catalog. Require catalog_seq
from this connection, as Peek already does.
No new RPC, server change, or keymap editor. Click the sidebar if the key
is not delivered.

Against T0's dirty baseline on main 87c816640872bdaf3dde34c501472e4d449cf5c2:
native/src/main.rs +912 (including tests), native/README.md +5.
Exclude unrelated work.
Sol TDD and Neon independent review PASS. Native 101 passed, both daemons
built, workspace 371 passed, 1 existing Docker/SSHD test ignored.
H1 macOS live: checked cycling, exclusions, expansion, and existing keys;
0 shortcut-derived bytes across 7 PTYs. For H1-5② Dubeolsik composition,
AppKit commits to the source PTY before switching (same as existing tabs).
Composition is not retained; no input leaked to the destination.
The user (2026-11-28) accepted this behavior and H2 Unverified.
Only the non-Mac matcher passed; without a GUI, OS/WM interception, AltGr,
and Ctrl+] detach in the DDG window were not verified.

Report: docs/archive/report/2026-11-28/room-switch-shortcut/FINAL.md
Plan: docs/archive/plan/room-switch-shortcut/README.md
Integration approval: <separate explicit approval date/time and local main scope>.
Remote push: <not approved unless separately authorized>.
Isolated re-verification: <actual results>.
Recover with a follow-up revert; do not rewrite history.
```
