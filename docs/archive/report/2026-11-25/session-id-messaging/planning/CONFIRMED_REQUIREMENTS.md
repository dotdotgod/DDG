## Confirmed Requirements, Design, and Decision Sources
- **Confirmed directly by the user**:
  - `1B` (preserve `session_id` on restart and apply `run_generation += 1`), `2A` (six `DDG_*` environment variables, socket RPC, and bridge CLI), `3A` (hidden background room and promotion via `session_move`), and two layers of server ownership (`ddg-terminal-server` + `ddg-agents-host`).
  - `Q1=A1` & `Q6` (allow single-host and cross-host messaging, `read_screen`, and `write_input`; retain GUI `ControlMode::Control`), `Q2=A2` (remove hidden sessions immediately on exit and notify the parent inbox), `Q3=A3` (back up v1 as `catalog.json.v1.bak.<ts>` with mode `0o600`, then initialize v2 and clean up surviving orphaned v1 PTYs), and `Q4+Q5=A4+Option 1` (Hub-only relay, with no other hosts' credentials held on remote hosts).
  - Role separation: Pi `openai/gpt-6.2-sol` handles implementation; Antigravity Neon handles planning, coordination, review, and design.
