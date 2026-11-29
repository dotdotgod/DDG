## Blockers, Open Decisions, Unverified Items, and Remaining Risks
- **One blocker before starting the execution session (observed environment state)**:
  - `hc machine ls` showed `remote-mac` as `connected`, and `pi auth check --model openai/gpt-6.2-sol` reported `ready` both locally and on `remote-mac`. However, **`/Users/dotdot/Workspace/dotdotgod-agents` did not exist on `remote-mac`** (`No such file or directory`).
- **Unverified**: This was a planning-only session. The build, unit tests, Docker E2E, and all manual GUI checks remain unverified and are left to the execution session.
- **Remaining risks**: (1) Restarting `ddg-agents-host` invalidates RAM-only tokens (a documented limitation); (2) `DDG_TERMINAL_SOCK` trusts processes with the same OS UID; (3) building `libghostty-vt` depends on the `GHOSTTY_VT_LIB_DIR` path.
