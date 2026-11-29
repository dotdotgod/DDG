## 1. Requirements, design decisions, and rejected alternatives

### Sources for confirmed decisions (`Phase B`–`Phase E`)
- **Requirements (`A1`–`A6`)**:
  - `A1`: Add dedicated `ddg run [agent]` and `ddg agent ...` commands and `--agent <id>` to existing `room create`/`session create`/`session split` commands. Keep 100% `DefaultShell` compatibility when the argument is omitted and officially update `docs/spec/REQUIREMENTS.md` §1.
  - `A2`: By default, `ddg run` creates a visible room and attaches interactively at once; `--bg`/`--background` creates a hidden background session.
  - `A3`: Use `~/.config/ddg/agents.json` (with `host_overrides`) as shared storage for the CLI and GPUI GUI. Keep `DefaultShell` for regular `+` tabs and provide a separate `AgentLauncher`.
  - `A4`: Include sessions reporting OSC 7501 and agent sessions launched by `ddg` in the list. Show hidden `rm_bg_*` sessions only while running and remove them immediately on exit.
  - `A5`: Phase one includes a built-in SVG catalog, OSC 7501 `app`, minimal OS `foreground` identifiers (`comm` and one interpreter script basename, no full `argv`), and local overrides from `~/.config/ddg/icons/` and `programs.json`. Remote hosts use built-in keys only.
  - `A6`: Deliver P0 + P1 in a single milestone, including pinning, `priority`/`grouped`/`manual` sorting, manual ordering, and the GUI `AgentSettingsModal`.
- **UX (`UX-1`–`UX-3`) and detailed policies (`D-1`–`D-4`)**:
  - `UX-1` / `D-1`: Background Peek attaches with `want_control=false` (`Readonly`); the [Request Control] banner action grants temporary control. In `Readonly`, `Esc` closes Peek. In `Control`, `Esc` goes to the terminal and `Cmd/Ctrl+W` or the button closes Peek (never call `close_tab)). Automatically release acquired control in all three `D-SEC-09` branches.
  - `UX-2` / `D-2`: When manually moving a parent and its child subtree within the pinned or unpinned section, snapshot the current display order and switch automatically to `manual`. The launcher has four choices: [New Tab in Current Room], [Split], [New Room], [Background].
  - `UX-3`: Collapsible two-section sidebar: Agents on top, capped at 45% height unless Rooms is collapsed; Rooms below. Running `ddg run` from an external shell creates a visible room in the current `cwd`.
  - `D-3`: `ddg agent show` masks `env` values by default (`--reveal-env` shows plaintext); block four dynamic loader variables (`LD_PRELOAD`, `LD_AUDIT`, `DYLD_INSERT_LIBRARIES`, `DYLD_FORCE_FLAT_NAMESPACE`) and allow `LD_LIBRARY_PATH`.
  - `D-4`: `host_overrides.env: BTreeMap<String, Option<String>>` (`null` removes inherited keys). When upgrading a legacy remote host without PID files, use exact matching of `ps -u "$(id -u)" -o pid=,args=` output to stop only `host` and then `core` safely (preserving `holder` and the PTY), then verify `"agent_activity_v1"` in `hello.features`.
- **Integration contracts (`RC-01`–`RC-06`)**:
  - Standardize on `AgentState::{ Idle, Working, Blocked, Done, Error }` and `BlockedKind::{ Permission, Question, Auth }`.
  - Keep `HostState.activities` in RAM only (does not trigger `save_catalog()` for `catalog.json`). Include `Standard` and running `rm_bg_*` in the operator channel. Isolate `rm_bg_*` and `tab_mark_seen` only at the `plugin_host.rs` and `hub.rs` boundaries.
  - `agents.json` v1 uses `argv: Vec<String>`; back up corrupt files as `agents.json.corrupt.<ts>[.<n>]` (`0o600`, `create_new`, `O_NOFOLLOW`).
  - Consolidate `ui.json` v2 on `collapsed_sections: BTreeSet<String>` and fix field loss in `ui_scale.rs`/`config_watch.rs`.
  - `MAX_ICON_BYTES = 128 KiB`, `roxmltree` XML AST allowlist, `512px` OOM guard, and `custom/<name>#<fnv64>`.

### Key rejected alternatives and rationale
- Replaced `catalog.json` v3 migration with uninterrupted backward compatibility on v2 and `HostHelloResult.features = ["agent_activity_v1"]` negotiation.
- Replaced the string-based SVG blocklist and addition of the external `sha2` crate with the `roxmltree` XML AST allowlist already in `Cargo.lock` and standard 64-bit FNV-1a hashing (zero new external crates).
- Replaced a `turn` counter and separate `tab_activity_snapshot` RPC with an atomic `activities` snapshot via `catalog_subscribe` and a delta channel gated by `after_reply`, eliminating the race.
- Replaced GPUI `with_animation().repeat()` spinning continuously at 60/120Hz with 125ms (8Hz) ticks in `Desktop::drain()` only when `has_visible_working_spinner()` is true, and 0Hz when idle.
- Deferred automatic injection of legacy agent CLI wrappers and automatic switching to project-local `.ddg/config.json` to P2 to keep security boundaries (RCE) separate.

---
