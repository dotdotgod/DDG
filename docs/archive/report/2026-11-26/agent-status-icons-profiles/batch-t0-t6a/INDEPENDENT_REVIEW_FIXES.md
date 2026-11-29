## 2. Defects found and fixed during independent review

1. **Inconsistent slug validation (`T2-B` follow-up)**: The `agents.json` validation regex allowed `a..b`, while `T1`'s `ddg_agents_proto::host::validate_agent_profile_slug` rejected `..`. Updated `crates/ddg-agents-transport/src/agent.rs` to call the `proto` validator directly and added a regression test.
2. **`msg.rs` regression after tightening `sanitize_display_text` in `T1` (`T4-B` follow-up)**: Removing `U+2028`/`U+2029` in `sanitize_display_text` caused `msg.rs:196` to return `"hithere"`. In `crates/ddg-agents-cli/src/msg.rs`, `plain()` now converts `U+2028`/`U+2029` to spaces before calling `sanitize_display_text`; 25/25 tests passed again.
3. **Pixel rounding error in `ui_zoom_resizes_the_tab_bar_and_sidebar` (`T5` follow-up)**: Aligned the `tab_bar` height and `canvas.y` calculations with GPUI 0.2.2 Taffy's integer pixel snapping by rounding `TAB_BAR_HEIGHT_REM * rem_px`; 53/53 tests passed again.

---
