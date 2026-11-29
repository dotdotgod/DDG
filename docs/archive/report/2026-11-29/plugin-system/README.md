# 2026-11-29 · Plugin system report index

- [PLANNING.md — Planning complete](PLANNING.md): Phases A–G, closure of the independent v4 design review, and implementation handoff. Implementation, testing, and merge into main were not performed.
- [Active plan](../../../../plan/plugin-system/README.md) · [Implementation tasks](../../../../plan/plugin-system/TASKS.md) · [Full report index](../../../README.md)

- [BATCH_I1_I10.md — Implementation batch complete](BATCH_I1_I10.md): R0 and I1–I10 approved; UT-01..08, S1, S4, seven-crate regression suite (621 passed / 0 failed / 1 ignored), and Windows cross-checks. S2 and S3 live tests NOT RUN; no final product completion report or merge.
- [VERIFY_V3.md — V3/S3 remote SSH verification complete](VERIFY_V3.md): Live SSH verification on `dotdot-embedding` PASS; fixed a noninteractive SSH `PATH` bug (`V3-FIX-1`) and reran the transport (62) and CLI (66) tests. Public GitHub Release over the live network and live Windows/mobile tests NOT RUN.
- [VERIFY_V2.md — V2/S2 live macOS window verification complete](VERIFY_V2.md): 5/5 PASS in an isolated live macOS GPUI window: badges, shortcuts/palette, overlay (`Esc`/`Shift+Esc`/promotion/`⌘⇧W`), dedicated tab survival after `⌘Q`, and `Settings > Plugins` (`Reload`/`Revoke`). Cleanup complete.
