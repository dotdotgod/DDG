# Execution Order and Readiness

[Windows and Linux installers planning report](../PLANNING.md)

In T0, confirm write ownership in the dirty worktree and the verification environment first. **G1** T1 (Rust/GUI) ∥ T2 (metadata) and **G2** T3 (MSI) ∥ T4 (DEB) have independent owners, with at most two Sol sessions open at once. T5 consumes the T1/T2 contracts. T6 is the sole workflow writer, connecting all producers, CLI changes, and installation procedures to CI and releases. V0 collects integration results without credentials. V1/V2 can verify actually signed builds only after K1/K2 are secured. Starting workers or scheduling execution is outside this report’s scope.
