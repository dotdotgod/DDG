## Implementation and review history

| Batch | Results and decisions |
|---|---|
| T0 | Baseline HEAD `2a3e854ff1e88c9c5940ed0de84897f37649d4d3`. 77 pre-existing modified files, 46 untracked, and 0 staged. The fingerprints record actual working files, not HEAD. Darwin arm64 and Bookworm arm64 Docker were available; no Windows installer runner was available. |
| G1: T1 ∥ T2 | T1 rejects package-manager-owned destinations up front in the local CLI and in the replacement helper when invoked directly, and binds the raw manifest bytes actually received to `--expected-manifest-sha256`. T2 retains only the existing five archives in v1 `artifacts` while including the final manifest and channel-specific companion files in SUMS. Verified that installer signing keys are separate from updater keys and that temporary private keys are stored outside the artifact directory. |
| G2: T3 ∥ T4 | T3 implemented the per-user x64 MSI, a lock preflight for four EXEs, PATH preservation, and a ZIP/MSI contract that uses one signed PE set. T4 implemented a producer for both Debian architectures, checks against actual ELF dependencies, three headless binaries, and a user unit disabled by default. The container lifecycle was exercised only on arm64. |
| G3: T5 → T1 staging fix → T5 re-verification | Implemented non-root first install, independent SUMS verification, runtime ownership checks, delegation to the existing CLI, and synchronized notices. In the initial live run, manifest A/B rejection worked, but a normal upgrade returned `EEXIST`: CLI/native passed the extractor a TempDir they had already created. Fixed **only the callers** without weakening tests or changing the extractor's safety contract. Downloads and macOS operation metadata go in a dedicated root; extraction and verified binaries go in a new `unpacked` directory. Removed the temporary blocking notice in the README only after observing stable and prerelease commits and their notices with the fixed binaries. |
| G3: T6 | After T1–T5 contracts were approved, one writer connected CI and release. The unsigned Windows build is separate from protected OIDC signing. Verification and publishing jobs check the hash of the receipt received directly from the signing job. A private draft can be created on an existing tag only after verification of the final file list, SUMS, Ed25519/GPG, and the v1 manifest. CI test artifacts are not promoted to GitHub Releases. The current source lacks the K1 pin and stops at preparation. |

SHA-256 hashes of the working-tree patches reviewed by Neon:

```
G1           f3428cd157c6497b57e8b667151772ed7500c086587a87adb165f5656e5aed80
G2           434201e6893b89c0879b5b4b32d5aa1ba131d966e53c7c3ad936094b81c89574
T1 staging   4a23f0f9076c5660f18d0500fa891b3823e8d5bc2ffc1bc95eb3300d35e51d89
T5 final     e662f56f33b8847331da4d100050a110ae48279da9869cd77747660cae8b1134
T6           ea7aa1ac2ba5192339dea0510092c630e7a8e6caba6a781e438a6f896cc955f9
```
