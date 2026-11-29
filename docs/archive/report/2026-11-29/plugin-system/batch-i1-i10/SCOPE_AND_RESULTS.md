## Scope, sequence, and results by role

| Sequence | Implementation and deliverables | Verification and verdict |
|---|---|---|
| R0 → I1 ∥ I2 | Checked the dirty tree, authorization, and callers. Shared manifest/wire/OpenRPC in `ddg-agents-proto`; HTTP-free `archive` feature and package hashes in `ddg-agents-update`. | UT-01, UT-02, schema synchronization, and host dependency check |
| I3 ∥ I4 | `NoSessionBridge` through the final `ddg-terminal-server` Core/Holder spawn; frozen copies, CAS, tombstones, and limited GC in `ddg-agents-host/src/plugin_store.rs`. | UT-02..04. Unsupported Holders reject only plugin PTYs. |
| I5 → I6 ∥ I7 | Physically separate `host-admin.sock`, limit of 8 connections and 64 MiB body, helper that does not start the daemon, and shared restart lock. Two host lanes with 8:1 fairness, visible-only projection, and badge ownership. Local CLI and `visible_demo/`. | UT-03..05 and S1 with real binaries |
| I8 | `plugins_v1`, separate framed snapshots and badge/action/overlay RPCs, and per-connection transport subscriptions. Live OpenRPC exposes only the seven public methods. | UT-05/06 and UT-08 server-side CAS. Batch 5 proto/host/transport: 240 passed, 1 ignored. Neon approved. |
| I9 ∥ I10 | `native/src/plugin_ui.rs` and HostBridge/menu/settings paths. CLI verification of public releases and the pinned SSH helper in `transport/src/remote_plugin.rs`. | Separate Cargo targets. Batch 6 native: 222 passed; CLI/transport/update: 174 passed, 1 ignored. Neon approved both. |
| Batch 7: V1, V4, V5 | Scenarios across two separate local hosts (distinct sockets and directories), integration regression checks, and the batch report and index. | Observations below. Not a substitute for V2/V3. |

Neon handled design and technical review; Astra led execution, independently reran verification, and reported; direct Sol children handled their assigned implementation and unit tests. I9 and I10 were opened in parallel only after I8. Both were verified in the Batch 6 **live tree**, not in isolated source that substituted separate `main.rs` peek-end work or `cli/src/update.rs`. The accepted I8/I9/I10 Sol sessions were closed after checking their generations. Batch 7 did not change product source or other work in progress.
