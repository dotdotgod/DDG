# Confirmed requirements, design, and decision sources

The user confirmed in Phase B and F/G instructions: ① remove hidden `BASE_UI_SCALE=0.9` so 100%=1×; ② assign all original UI and terminal base values directly as `round(×0.85)` integers; ③ keep zoom min/max/step/default at `50/200/10/100`; ④ preserve uncommitted work and user preferences. Existing v2 90 opens as 90, without automatic adjustment or schema change. Do not confuse the app default with the current file value. Cross-checked the **current worktree** for `native/src/{ui_scale,main,layout,update_modal,terminal_canvas,icons,config_watch}.rs`, `native/README.md`, `docs/spec/REQUIREMENTS.md`, and existing active and archived plans.

[Back to the planning report](../PLANNING.md)
