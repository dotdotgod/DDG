# 2026-11-27 23:38 KST · R0 document corrections closed

Neon corrected the [design](../../../../../plan/ui-base-scale-85/DESIGN.md) and [tests](../../../../../plan/ui-base-scale-85/TESTS.md), then updated affected role reviews in the same session. Astra rechecked both originals, [tasks](../../../../../plan/ui-base-scale-85/TASKS.md), and current worktree source in a separate context. This is **document and source verification**, not a record of passing product tests.

| Counterexample | Closure evidence rechecked by Astra |
|---|---|
| R1 | Settings label 240→204, compact 185→157. For existing update-row `scale.px(200.)`, change only the operand to 170. |
| R2 | Keep the temporary 100% reset badge (~1.5s) and notify; do not save unchanged values. Refresh cache by grid/device-scale key. |
| R3 | Right column: update→tab→reset→old-host→peek. Count each visible height once: at 100%, update+tab+reset=82, tab bottom=55. Hidden tabs contribute 0. Distinguish split body from full canvas. |
| R4 | US-01 returns to 100% and checks 157/170/204 and both sides of each. Compare text/dot only when update status exists. Distinguish close glyph 9 from click box 17. |
| R5 | US-01 requires exported temporary CONFIG/STATE/RUN/PLUGINS paths, private creation and auto_check off, checking local socket/catalog ahead of time, and shutting down the dedicated daemon. Do not run if isolation is uncertain. |
| R6 | Startup failure→default, live invalid→last good value, deletion→default. UT-2 specifies accepting valid v2 JSON at 65,536 bytes and rejecting it at 65,537. |
| R7 | UT-6 distinguishes actual panel width in a wide window from maximum width of a long tooltip. Update/tooltip are separate paths; successful font advance and fallback are judged separately. |

**Verdict: R1–R7 all closed.** Next, the separately assigned execution session checks worktree, conflicts, and Ghostty at R0, then runs T1→T2→V1→C1. No implementation, product verification, or merge; live risks and explicit approval requirements stand.

[Back to the planning report](../PLANNING.md)
