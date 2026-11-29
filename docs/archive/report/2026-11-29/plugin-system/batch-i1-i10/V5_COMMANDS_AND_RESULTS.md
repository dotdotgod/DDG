## V5 — Commands and results

Uncommitted live tree on top of `HEAD 2a3e854`, macOS 26.6.2 `aarch64-apple-darwin`, rustc 1.100.0. Removed the managed session's `DDG_*` variables from test processes and set private temporary `DDG_STATE_DIR`, `DDG_RUN_DIR`, `DDG_CONFIG_DIR`, and `DDG_PLUGINS_DIR`. `PATH="$HOME/.cargo/bin:$PATH"`, `GHOSTTY_VT_LIB_DIR=/tmp/ddg-vt.t10r26/ghostty-vt.xcframework/macos-arm64_x86_64`.

```sh
cargo build --locked --offline -p ddg-agents-cli -p ddg-agents-host -p ddg-terminal-server
cargo test --locked --offline -p ddg-agents-proto -p ddg-agents-update -p ddg-agents-transport -p ddg-terminal-server -p ddg-agents-host -p ddg-agents-cli -p ddg-agents-native
cargo tree --locked --offline -p ddg-agents-host
cargo tree --locked --offline -p ddg-agents-host -i reqwest
cargo check --locked --offline --target x86_64-pc-windows-gnu -p ddg-agents-update --no-default-features --features archive --tests
cargo check --locked --offline --target x86_64-pc-windows-gnu -p ddg-terminal-server --tests
cargo check --locked --offline --target x86_64-pc-windows-gnu -p ddg-agents-host --bin ddg-agents-host
```

| Crate | passed | failed | ignored |
|---|---:|---:|---:|
| ddg-agents-proto | 64 | 0 | 0 |
| ddg-agents-update | 47 | 0 | 0 |
| ddg-agents-transport | 61 | 0 | 1 |
| ddg-terminal-server | 45 | 0 | 0 |
| ddg-agents-host | 116 | 0 | 0 |
| ddg-agents-cli | 66 | 0 | 0 |
| ddg-agents-native | 222 | 0 | 0 |
| **Total across 7 crates** | **621** | **0** | **1** |

`cargo build`, `cargo test`, and all three Windows `cargo check` commands exited 0. The nested child test's separate `1 passed; 34 filtered out` line was not counted twice. The ignored test, `live_docker_exec_sshd_control_takeover_and_restart_restore`, requires the `ddg-agents-host:test` Docker image. The forward tree resolved from `ddg-agents-host v0.1.0` and contained zero `reqwest` entries. The reverse query exited 101 with `package ID specification 'reqwest' did not match any packages`. Together with the successful forward query, this confirms **no dependency path**. There were existing warnings for unused test helpers and future incompatibility in `block`/`proc-macro-error2`, but no failures or additional skips.

| Test | Evidence from this run |
|---|---|
| UT-01/02 | v1/v2 manifests, duplicate and path rejection, OpenRPC schema synchronization; extraction and tree-hash golden vectors, cold-start corruption, path overlap, and GC |
| UT-03/04 | Frozen copies, release of old descriptors, parallel CAS for different names, reaping failed candidates and restoring the previous active instance; `security_negative_boundaries` 7/7, real peer/NoSessionBridge, older Holders, projection, and enforcement of own-badge ownership |
| UT-05/06 | Admission, 8:1 fairness, final overflow, FIFO and generation protection; concurrent overlay opens, delayed close after promotion, and orphans; `ut06_real_legacy_catalog_and_plugin_stream_are_isolated_with_badge_cleanup_and_readonly_tui` and cache invalidation on reconnection |
| UT-07/08 | No credentials sent, asset binding and redirect restrictions, no transfers before approval, `commit_uncertain`, and XDG pin mismatch (isolated fixture); seven new UT-08 tests covering host target/generation CAS, native keys/IME, A→B→A, late lease, badges, and resubscription |
