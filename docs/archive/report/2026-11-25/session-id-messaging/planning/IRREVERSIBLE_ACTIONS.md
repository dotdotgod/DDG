## Irreversible Action Decisions
- **Execution status**: **None performed (0)** — this planning session produced documentation only.
- **Irreversible actions to watch for in the execution session**:
  - **Scope**: Resetting the user's production v1 `~/.local/state/ddg/catalog.json`, modifying `~/.config/ddg/hosts.json` or `~/.ssh`, and synchronizing files to `remote-mac`.
  - **Rationale, recovery, and approval conditions**: All tests and scenarios must use isolated scratch `DDG_*_DIR` directories so they do not touch production data. Applying changes to the production environment, synchronizing `remote-mac`, or making an exception to run local `pi` requires explicit user approval during S0 of the execution session. This report does not replace that approval.
