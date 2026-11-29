## Task Order, Dependencies, and Parallel Groups
- Sequential/parallel DAG: `S0(investigation and synchronization check)` → `S1(proto + OpenRPC)` → **`[S2-A(terminal-server) ∥ S2-B(transport)]`** → `S3-A(host core/token/plugin)` → **`[S3-B(host cli/hub) ∥ S4(native GPUI)]`** → `S5-A(workspace + Docker scenario 1)` → `S5-B(manual GUI scenario 2)` → `S5-C(final report and archive)`.
- Parallelization rationale: `S2-A`∥`S2-B` and `S3-B`∥`S4` have fully separate crates, files, and shared state, with no conflicts.
