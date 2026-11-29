## 5. Draft handoff for a future `main` merge or squash commit

Include the following in the commit message when merging or squash-committing these changes in the Git repository:

```text
Add tab icons, OSC 7501 agent status, agent list, and ddg default agent profiles

Plan: docs/archive/plan/agent-status-icons-profiles/README.md
Report: docs/archive/report/2026-11-26/agent-status-icons-profiles/FINAL.md

Decisions:
- A1-A6: Dedicated `ddg run`/`ddg agent`/`--agent` with 100% `DefaultShell` compatibility,
  shared `~/.config/ddg/agents.json` (+ `host_overrides`), OSC 7501 + OS foreground hint +
  local SVG/programs overrides (remote built-in keys only), single P0+P1 milestone.
- UX-1..3 / D-1..4 / RC-01..06: Collapsible 2-section sidebar, 22px split headers, Peek
  Readonly-by-default (`want_control=false`) with temporary claim/release, 4-target launcher,
  `AgentState::{Idle,Working,Blocked,Done,Error}` in RAM-only `HostState.activities`,
  `roxmltree` XML AST SVG whitelist (128 KiB / 512px guard), 8Hz/0Hz spinner gate,
  and pinned legacy remote host safe upgrade preserving `holder`/PTY PIDs.

Excluded alternatives:
- catalog.json v3 migration (kept v2 + `agent_activity_v1` negotiation), string-based SVG
  blacklist, `sha2` crate addition, `turn`/`tab_activity_snapshot`, 60Hz `with_animation()`.

Verification:
- Unit & integration PASS across all 7 affected crates (proto 37, vt 17, transport 34,
  terminal-server 23, host 46, cli 30, native 53 + `--check-vt`) and `ddg-agents-os` (5).
- Real-env scenarios PASS: A1-core, A2 (SIGKILL 1 MiB tail + catalog invariance),
  A1-live-agents (`pi 1.6.1` OSC 7501 live / `codex 0.166.0` foreground fallback),
  A3 (Docker multi-host + zero-downtime legacy upgrade preserving holder/PTY PIDs).
- Unverified / remaining risks: T6-B human GUI verification (H1-H2), `claude` CLI (not
  installed), live paid LLM turns, Linux desktop GUI & WAN SSH (R-01..R-04).
```
