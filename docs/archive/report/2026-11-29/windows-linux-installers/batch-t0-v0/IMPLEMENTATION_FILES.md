## Complete implementation file list (36 unique paths)

Braces denote only the listed filenames. Of the three staging fix files, only `update/app.rs` adds a path compared with G1. This report and the two indexes are not included in the implementation file count.

| Owner | Paths |
|---|---|
| T1 | `crates/ddg-agents-update/Cargo.toml`, `crates/ddg-agents-update/src/{managed.rs,error.rs,lib.rs,tests.rs}` |
| T1 | `crates/ddg-agents-cli/src/{args.rs,update.rs,SKILL.md}`, `crates/ddg-agents-cli/tests/update_cli.rs` |
| T1 | `crates/ddg-agents-host/src/daemon_swap.rs`, `crates/ddg-agents-host/tests/daemon_handoff.rs`, `native/src/{update_controller.rs,update_apply.rs}` |
| T1 staging | `crates/ddg-agents-cli/src/{update.rs,update/app.rs}`, `native/src/update_apply.rs` |
| T2 | `scripts/release/{generate-manifest.py,test_generate_manifest.py}` |
| T3 | `scripts/release/{package-windows-msi.ps1,test-package-windows-msi.ps1}`, `assets/windows/{ddg-agents.wxs,InstallerChecks.cpp,Authenticode.cs,ddg.ico,msi-managed.txt,setup.rtf,README.md}` |
| T4 | `scripts/release/{package-linux-deb.sh,test-package-linux-deb.sh}`, `assets/linux/{copyright,ddg-agents-host.service}` |
| T5 | `scripts/release/{install.sh,test-install.sh}`, `README.md` |
| T6 | `.github/workflows/{ci.yml,release.yml}`, `scripts/release/{verify-installer-release.py,test_verify_installer_release.py}` |

**Scope check:** No implementation files were edited during V0. For 34 files, bytes and modes match the final approved snapshot. `crates/ddg-agents-cli/src/{args.rs,SKILL.md}` also contain plugin changes from another task, so their full-file hashes differ, but all approved T1 additions are still present. Unrelated working-tree changes were not reverted. `git diff --check` and `git diff --cached --check` exited 0, and the index was unchanged. The following match the **actual bytes at T0**, not HEAD.

```
Cargo.lock                               edbfd6e3cf10a1091fdd8668bacfd104748c0c878468ace551fdf60118bff162
crates/ddg-agents-update/src/archive.rs  f0fee3edc4375be502806494318698f97ca0327de6088a1a380c921ca2fae6b0
crates/ddg-agents-update/src/integrity.rs 7b8bbf6f4c352fad29d556984f08bc4e699c82d4dbb8e95dde24badd423c19e2
```
