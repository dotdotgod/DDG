## 5. Unverified items and remaining risks

1. **`T6-B` manual GUI verification (`H1`, `H2`) — `Unverified`**:
   - A human tester must open a real GPUI window to check the two-section sidebar (45% cap, lifted when Rooms collapses; `160px` truncation; hover tooltips), 22px split pane headers (50%/100%/150% zoom), clearing indicators as `seen` when the window regains focus via `observe_window_activation`, 0Hz idle CPU behavior, the four `AgentLauncher` choices, `AgentSettingsModal` keyboard/conflict/recovery UI, and local SVG hot-swap rasterization.
2. **External CLI coverage — `Unverified`**: `claude` CLI not installed; paid live LLM turns in `pi`/`codex` not tested.
3. **Non-macOS desktop and WAN SSH — `Unverified`**: Real GPUI windows on Linux X11/Wayland and real WAN packet loss.
4. **Known limitations**: `modal_text_input` does not support Korean IME composition or positioning the cursor within the text. If `core` receives `SIGKILL` after output exceeds the 1 MiB `tail`, the preceding OSC 7501 state is lost. The workspace root `Cargo.lock` needs to be synchronized with `native/Cargo.toml` (`roxmltree`, `libc`) before a `--locked` build.

---
