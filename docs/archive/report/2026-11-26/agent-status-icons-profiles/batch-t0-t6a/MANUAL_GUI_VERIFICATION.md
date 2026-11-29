## 6. Next steps: How to run `T6-B` manual GUI verification

To verify `H1` and `H2` in isolation without touching the live configuration (`~/.config/ddg`), launch the app with the command below and follow the `H1` and `H2` checklists in [SCENARIOS.md](../../../../plan/agent-status-icons-profiles/SCENARIOS_GUI.md#steps).

```sh
WORK="$(mktemp -d /tmp/ddg-gui-verify-XXXXXX)"
mkdir -p -m 0700 "$WORK/cfg" "$WORK/state" "$WORK/run" "$WORK/plugins" "$WORK/cfg/icons"
env DDG_CONFIG_DIR="$WORK/cfg" DDG_STATE_DIR="$WORK/state" DDG_RUN_DIR="$WORK/run" \
    DDG_PLUGINS_DIR="$WORK/plugins" DDG_HUB_ENABLED=0 \
    GHOSTTY_VT_LIB_DIR=/tmp/ddg-vt.t10r26/ghostty-vt.xcframework/macos-arm64_x86_64 \
    cargo run -p ddg-agents-native
```
