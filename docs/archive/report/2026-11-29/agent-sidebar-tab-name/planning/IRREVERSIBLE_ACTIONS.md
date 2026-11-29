## Irreversible actions and unverified items

| Area | Rationale, alternatives, and recovery limits | Approval / execution status |
|---|---|---|
| Live deployment and mixed-version rollout | The breaking CLI semantics and OS disclosure boundary affect users. Do not deploy the host first without migration guidance or a prior or simultaneous Native rollout. Rolling back code cannot undo created tabs, promotions, or notifications already exposed. | Deployment is outside this plan. Separate release/operations authorization is required. **Not performed.** |
| C1 archiving / C2 integration into main | Archiving before acceptance can be mistaken for implementation completion. Leave the plan in its active location. Integration must not include other workers' WIP. Reverting a merge or squash adds a new history change; it does not delete records or restore runtime state. | C1 after the full scope is complete; C2 after explicit approval and authorization. Push and install permissions are separate. **Not performed.** |
| Live PTY checks and cleanup | Clean up only isolated local test IDs. Do not close production sessions or grant yourself permissions. | Not performed before separate V2 execution and environment approval. |

**Remaining risks:** OS titles with a new host and older Native, distinguishing long or identical aliases, partial failure of two-step promotion, old `--name` semantics in scripts, other teams' WIP, and an unavailable live test environment. The design addresses these risks, but there is no implementation evidence yet. If follow-up tests fail or a required environment is unavailable, report only that batch as partial or blocked; do not declare an overall PASS or completion. No product decisions are pending.
