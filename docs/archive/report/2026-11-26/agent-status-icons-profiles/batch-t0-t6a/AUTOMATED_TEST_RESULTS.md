## 3. Automated test results (seven target crates)

> At verification time, another parallel task (`ddg-upd-t2`) was editing the out-of-scope crate `crates/ddg-agents-update`, so the final integrated regression run used `--workspace --exclude ddg-agents-update`. This plan did not change `ddg-agents-update`. Before those parallel edits, the full `cargo test --workspace` had passed: 257 passed / 0 failed / 1 ignored.

| Crate | Result | Notes |
|---|---|---|
| `ddg-agents-proto` | **35 unit + 2 compat = 37 PASS** | OpenRPC 1.3 snapshot matched; `rustfmt --check` PASS |
| `ddg-agents-vt` | **17 PASS** | Includes `UT-VT-01..02` |
| `ddg-agents-transport` | **33 unit + 1 local integration PASS** | `docker_live`: 1 ignored; `rustfmt --check` PASS |
| `ddg-terminal-server` | **19 unit + 4 integration = 23 PASS** | Includes `UT-TERM-01..04` |
| `ddg-agents-host` | **30 unit + 16 integration = 46 PASS** | `UT-HOST-01..03`; `rustfmt --check` PASS |
| `ddg-agents-cli` | **25 unit + 5 `cli_e2e` = 30 PASS** | `UT-CLI-01..02`; `rustfmt --check` PASS |
| `ddg-agents-native` | **53 PASS** + `--check-vt` PASS | `UT-NATIVE-01..04`, `libghostty-vt initialized`; `rustfmt --check` PASS |
| `ddg-agents-os` | **5 PASS** | Existing regression coverage verified |

---
