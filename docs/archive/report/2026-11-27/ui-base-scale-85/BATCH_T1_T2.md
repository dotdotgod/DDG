# Implementation report: Native UI base size at 85%

## Scope: Implementation batch

- Task/batch ID: **T1–T2**. R0 checked the environment and worktree. T1 then covered base values and UT-1..3, followed by T2 view integration, UT-4..7, and the full native test suite.
- Batch status: **Complete (V1 and C1 remain in the overall plan).**
- Overall status: T1 and T2 implementation and automated verification complete (95/95); V1 live-window verification and C1 pending. Neon’s independent verdict: **conforms to design; T1/T2 accepted; no corrections requested.**

## Deliverables, confirmed requirements, and design decisions

[Active plan](../../../../plan/ui-base-scale-85/README.md) · [Design](../../../../plan/ui-base-scale-85/DESIGN.md) · [Tests and US-01](../../../../plan/ui-base-scale-85/TESTS.md) · [Tasks A–F](../../../../plan/ui-base-scale-85/TASKS.md) · [Planning report and R1–R7 closure](PLANNING.md)

The user approved rounding 85% of the original logical dimensions once to get integer base values, then applying only user zoom once at runtime. There is no hidden 0.9 multiplier or automatic v2 migration. At 100%, the factor is 1×. An existing 90% setting and other v2 fields stay as they are until the user resets. No scope or design changes.

| Task | Files changed | Changes owned by the batch |
|---|---|---|
| T1 | `native/src/ui_scale.rs` | Removed the hidden multiplier; rem 14, terminal 12. Kept the 7px floor and 50/200/10/100 contract. Tested accepting valid v2 JSON at 65,536 bytes and rejecting it at 65,537. |
| T1 | `native/src/layout.rs` | Divider 4→3. Checked nested panes and hit areas, with 202/101 available in the parent. |
| T2 | `native/src/main.rs` | Sidebar min/initial/max 136/190/357, label thresholds 157/204, header 19, Peek 49, reset 27. Launcher/Settings widths 429/544 are converted once inside the panel. Picker 111, tooltip max 306; effective font size × (8.43/14) only when measurement fails. Tested actual view thresholds, coordinates, and reset persistence. |
| T2 | `native/src/update_modal.rs` | Banner 27; only the operand in the existing status-label comparison changed, 200→170; modal 442 converted once. |
| T2 | `native/src/terminal_canvas.rs` | In the existing untracked file, changed only the default grid (7,14,12) and the 12×3 dirty/full test area of 84×42. |
| T2 | `native/src/icons.rs` | Tests only: added 12/24px rasters and kept the existing samples and 48px decode. |
| T2 | `native/README.md` | Updated only the zoom paragraph: v2 90%=0.9× (12.6/10.8px), reset is optional, and no reset is needed if already at 100%. |

## Task order and preservation of the shared worktree

R0 → both T1 modules passed → the same Sol implemented and verified T2 → Astra reverified → Neon independently reviewed. At R0, the team recorded modified, untracked, and deleted entries, plus hashes or absence for 62 writable paths. The baseline for `main.rs` was its state after the file-drop owner finished verification; all three file-drop regressions also passed. `terminal_input.rs` matched that handoff; `terminal_interaction.rs`, `antigravity.svg`, and `config_watch.rs` matched R0. The existing untracked canvas was compared by file contents.

The Intel installer work in crates, workflows, `host_bridge.rs`, and the native README introduction, plus the room-switch plan and index, were separate. They were preserved and are not Sol deliverables.

## Roles, reviews, and verification evidence

Sol (`openai/gpt-6.2-sol`, medium) implemented and tested. Astra (`openai/gpt-6.2-astra`, high) compared diffs and actual test logs for A–F, then reran verification. Both used Rust/Cargo 1.100.0 stable and `GHOSTTY_VT_LIB_DIR=/tmp/ddg-vt.t10r26/ghostty-vt.xcframework/macos-arm64_x86_64`. Final T2 verification used a separate `CARGO_TARGET_DIR=/tmp/ddg-ui-scale85-target.wttQw0`.

Sol used `cargo test -p ddg-agents-native <필터>` (where the placeholder is the filter). These are final pass counts, all with exit code 0, no failures, and no ignored tests. No filter was counted as passing with zero tests selected.

| Filter | Passed |
|---|---:|
| `ui_scale::tests` | 7 |
| `layout::tests` | 5 |
| `scaled_layout_keeps_sidebar_and_split_dividers_in_pointer_coordinates` | 1 |
| `peek_layout_and_shortcuts` | 2 |
| `ui_zoom_resizes_the_tab_bar_and_sidebar` | 1 |
| `update_banner_and_reset_notice_both_offset_the_canvas` | 1 |
| `modal_and_tooltip_widths_scale_once` | 1 |
| `font_grid_uses_measured_advance_or_calibrated_fallback` | 1 |
| `resetting_zoom_preserves_v2_preferences_and_skips_unchanged_write` | 1 |
| `terminal_canvas::tests` | 3 |
| `antigravity_resvg_rasters_keep_the_mask_and_color` | 1 |
| `config_watch::tests` | 3 |

Full command: **`cargo test -p ddg-agents-native`**. This was the same set of 95 tests three times, not 285 distinct tests.

| Runner | Passed / failed / ignored / filtered out | Exit code | Test duration |
|---|---|---:|---:|
| Sol final rerun (t650) | 95 / 0 / 0 / 0 | 0 | 0.83s |
| Astra separate rerun (t651) | 95 / 0 / 0 / 0 | 0 | 0.90s |
| Antigravity Gemini 4 Neon independent rerun | 95 / 0 / 0 / 0 | 0 | 0.86s |

The initial T1 RED runs were ui_scale 6 passed/1 failed and layout 4 passed/1 failed. A compile error in external bootstrap code during T2 blocked the run before tests started. Correcting the actual view-boundary fixture and the picker width at 150% brought the full suite from 93/95 to 94/95 to 95/95. No user settings or crates were changed to make the tests pass.

**Neon independent review:** Neon compared `git status --short -- native` with the actual changes in all seven files. Neon found no remaining `BASE_UI_SCALE` or missed literals in the implementation paths, confirmed the full test suite and `git diff --check -- native` (exit 0), and accepted T1 and T2. Astra’s diff check also exited 0. No fixes were sent back to the implementer; only `ui-scale-85-impl` (t642) was closed and removed.

## Unverified items and prerequisites for the next execution session

1. **V1 pending:** Run [US-01](../../../../plan/ui-base-scale-85/TESTS.md) with isolated config/state/run/plugins on a real display. Headless results do not establish Korean text or icon legibility at 1x/2x, close-button operation at 50%, IME candidate-window behavior or last-row clipping, or behavior around 157/170/204px at 100%. Record unavailable devices or states as unverified.
2. **C1 pending:** After receiving V1 results and unverified combinations, make the overall determination and write the final report. Move the plan to the archive only if the full scope is complete.

## Irreversible actions, archiving, and merge into main

No irreversible actions. The actual report is [this batch report](BATCH_T1_T2.md), linked with the [report index](README.md) and [active plan](../../../../plan/ui-base-scale-85/README.md). The planning report was not overwritten. The plan was not moved, no `FINAL.md` was written, and no commit, merge, push, or release was performed. **Commit, merge, and push each require explicit user approval.** Batch acceptance is not approval to integrate or release.
