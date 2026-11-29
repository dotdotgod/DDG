## Archive and main merge record
- **Report**: [PLANNING.md](../PLANNING.md) (`docs/archive/report/2026-11-26/github-update-system/PLANNING.md`)
- **Report index**: [README.md](../README.md) (`docs/archive/report/2026-11-26/github-update-system/README.md`)
- **Completed plan**: Remains active at [docs/plan/github-update-system/README.md](../../../../../plan/github-update-system/README.md) (not archived in Phase G).
- **Cross-links and indexes**: Updated `docs/plan/README.md`, `docs/archive/README.md`, and this report's index.
- **Main merge and commit status**: **Not run** (planning stage, `.git` not initialized; awaiting `GATE-01` and `GATE-06` approval).
- **Merge/squash commit message template** (`T8-A` handoff; do not force-add the archive if covered by `.gitignore`):
  - Paths: `docs/archive/plan/github-update-system/README.md`, `docs/archive/report/YYYY-MM-DD/github-update-system/FINAL.md`
  - Decisions, alternatives, and scope: `A1`–`A18` (`A14→A16`, `A17`, `A18`), `SEC-D-01` anonymous pipe, `DN-02` Core Detach, `SEC-D-02` single `zip`, `SEC-E-01` five-part `codesign -R`, aligned `requirements.md`. Excluded: in-place `ContainerSsh` updates, returning `host-admin` tokens, `PendingRestart`/`skipped_version`, and `ditto`.
  - Approvals, verification, and risks: Approval record for `GATE-01`–`GATE-06`, actual `cargo test --workspace` (22 UTs) and `US-01`–`US-06` results (mark unverified items), and remaining risks `R-01`–`R-05`.
