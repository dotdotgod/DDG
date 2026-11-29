## 4. Unverified items and remaining risks

1. **`T6-B` manual GUI verification (`H1`, `H2`) — `Unverified` (`R-03`)**: No human tester has yet checked the real GPUI 0.2.2 window: two-section sidebar (45% cap, lifted when Rooms collapses; 160px truncation), 22px split headers (50%/100%/150% zoom), clearing indicators as `seen` when the window regains focus via `observe_window_activation`, 0Hz idle CPU behavior, live `AgentLauncher`/`AgentSettingsModal` interactions, and local SVG hot-swap rasterization.
2. **External agent coverage — `Unverified` (`R-02`)**: `claude` CLI not installed; paid live LLM turns in `pi`/`codex` not tested.
3. **Non-macOS desktop and WAN SSH — `Unverified` (`R-01`, `R-04`)**: Real GPUI windows on Linux X11/Wayland, `ps` behavior on nonstandard remote login shells, and WAN packet loss.
4. **Known limitations**: `modal_text_input` does not support Korean IME composition or positioning the cursor within the text. A `SIGKILL` to `core` can lose the OSC 7501 state from just before output exceeded the 1 MiB `tail`.

---
