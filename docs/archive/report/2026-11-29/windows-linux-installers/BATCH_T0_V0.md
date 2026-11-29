# Windows·Linux 설치 패키지 — T0–T6 / V0 부분 배치 보고 (2026-11-29)

**T1–T6와 업데이터 스테이징 수정은 Neon 리뷰 PASS. V0에서 지정한 로컬·무자격증명 검사는 모두 종료 코드 0이다.** 이는 출시 승인이 아니다. Windows 실기, 호스팅 CI, 운영 서명 및 공개 검증은 남아 있으며 V0 결과는 Neon 최종 기술 확인에 제출한다. [활성 계획](../../../../plan/windows-linux-installers/README.md) · [설계](../../../../plan/windows-linux-installers/DESIGN.md) · [태스크](../../../../plan/windows-linux-installers/TASKS.md) · [선행 계획 보고](PLANNING.md)

## 구현 및 리뷰 이력

| 배치 | 결과와 결정 |
|---|---|
| T0 | 기준 HEAD `2a3e854ff1e88c9c5940ed0de84897f37649d4d3`. 기존 수정 77개·미추적 46개·staged 0개. HEAD가 아니라 실제 작업 파일을 지문으로 기록했다. Darwin arm64와 Bookworm arm64 Docker 사용 가능, Windows 설치 러너 없음. |
| G1: T1 ∥ T2 | T1은 로컬 CLI와 직접 호출한 교체 헬퍼에서 패키지 관리자 소유 목적지를 먼저 거부하고, 실제로 받은 manifest 원바이트를 `--expected-manifest-sha256`에 바인딩한다. T2는 기존 5개 아카이브만 v1 `artifacts`에 유지하면서 최종 manifest와 채널별 부속 파일을 SUMS에 포함한다. 설치 서명 키와 업데이터 키 분리, 임시 개인키의 산출물 디렉터리 외부 보관을 검증했다. |
| G2: T3 ∥ T4 | T3은 사용자별 x64 MSI, 4개 EXE 잠금 사전 검사, PATH 보존, 단일 서명 PE 집합을 사용하는 ZIP/MSI 계약을 구현했다. T4는 두 Debian 아키텍처용 생산자, 실제 ELF 의존성 검사, 3개 헤드리스 바이너리와 기본 비활성 사용자 유닛을 구현했다. 컨테이너 수명주기는 arm64에서만 실측했다. |
| G3: T5 → T1 스테이징 수정 → T5 재검증 | 비루트 최초 설치·독립 SUMS 검증·런타임 소유권 검사·기존 CLI 위임·고지 동기화를 구현했다. 초기 실측에서 manifest A/B 거부는 성공했지만 정상 업그레이드는 `EEXIST`: CLI/native가 이미 생성한 TempDir를 추출기에 전달했다. 시험을 약화하거나 추출기의 안전 계약을 바꾸지 않고 **호출부만** 수정했다. 다운로드와 macOS 작업 메타데이터는 전용 루트에, 압축 해제와 검증된 바이너리는 새 `unpacked`에 둔다. 수정 바이너리로 안정·프리릴리스 커밋과 고지를 실측한 후에만 README의 임시 차단 문구를 제거했다. |
| G3: T6 | T1–T5 계약 승인 후 한 writer가 CI와 릴리스를 연결했다. Windows 비서명 빌드와 보호된 OIDC 서명을 분리하고, 검증·게시 잡은 서명 잡에서 직접 받은 receipt 해시를 검사한다. 최종 파일 목록·SUMS·Ed25519/GPG·v1 manifest 검증 이후에만 기존 태그에 비공개 draft 생성이 가능하도록 구성했다. CI 테스트 산출물은 GitHub Release로 승격하지 않는다. K1 핀이 없는 현재 소스는 준비 단계에서 중단된다. |

Neon이 검토한 작업트리 기준 패치 SHA-256:

```
G1           f3428cd157c6497b57e8b667151772ed7500c086587a87adb165f5656e5aed80
G2           434201e6893b89c0879b5b4b32d5aa1ba131d966e53c7c3ad936094b81c89574
T1 staging   4a23f0f9076c5660f18d0500fa891b3823e8d5bc2ffc1bc95eb3300d35e51d89
T5 final     e662f56f33b8847331da4d100050a110ae48279da9869cd77747660cae8b1134
T6           ea7aa1ac2ba5192339dea0510092c630e7a8e6caba6a781e438a6f896cc955f9
```

## 구현 파일 전체 목록 (36개 고유 경로)

중괄호는 나열된 파일명만 뜻한다. 스테이징 수정 3개 중 `update/app.rs`만 G1 대비 추가 경로다. 이 보고서와 두 목차는 구현 파일 수에서 제외했다.

| 담당 | 경로 |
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

**작업 범위 검사:** V0 중 구현 파일은 편집하지 않았다. 34개는 최종 승인 스냅샷과 바이트·모드가 일치한다. `crates/ddg-agents-cli/src/{args.rs,SKILL.md}`에는 다른 작업의 plugin 변경이 함께 있어 전체 파일 해시는 다르지만, 승인된 T1 추가 행은 모두 남아 있다. 관련 없는 작업트리 변경은 되돌리지 않았다. `git diff --check` 및 `git diff --cached --check` 종료 0, 인덱스 불변. 다음은 HEAD가 아니라 **T0 당시의 실제 바이트**와 동일하다.

```
Cargo.lock                               edbfd6e3cf10a1091fdd8668bacfd104748c0c878468ace551fdf60118bff162
crates/ddg-agents-update/src/archive.rs  f0fee3edc4375be502806494318698f97ca0327de6088a1a380c921ca2fae6b0
crates/ddg-agents-update/src/integrity.rs 7b8bbf6f4c352fad29d556984f08bc4e699c82d4dbb8e95dde24badd423c19e2
```

## V0: 실제 실행 명령과 결과

아래 원본 로그 경로는 로컬 증거 디렉터리 `E=~/.gemini/antigravity-cli/brain/17884495-5510-4d74-8729-cc9e901f20cc/scratch/inst-exec-v0-evidence` 기준이다. Docker는 `linux/arm64`, 로컬 Bookworm 이미지 `sha256:75d26c23c24cc6ea1cdabf0714a6bff8fd7bf3248716043fd7ae86dac7f41b94`, `--network none --pull=never`, 저장소·fixture 읽기 전용 마운트로 실행했다. 테스트 전용 키만 사용했다.

| 검사 | 명령 | 종료 / 관측 | 원본 로그 |
|---|---|---|---|
| macOS Rust | `cargo build --locked -p ddg-terminal-server`; `cargo test --locked -p ddg-agents-update -p ddg-agents-cli -p ddg-agents-host` | 0 / 0, **226 passed**, failed/ignored 0. 외부 전용 CARGO_TARGET_DIR, 임시 HOME/DDG/XDG, `DDG_UPDATE_SCHEMA` unset. | `mac.sh`, `astra-mac-core.log`, `astra-mac-tests.log` |
| macOS native | `cargo check --locked -p ddg-agents-native`; `cargo test --locked -p ddg-agents-native update` | 0 / 0, **14 passed**, 198 filtered, failed/ignored 0. G1에서 `TabRecord.plugin_origin` 때문에 막혔던 테스트 타깃이 현재 통합 트리에서 컴파일·실행됐다. 전체 native 테스트 실행을 뜻하지 않는다. | `astra-mac-native.log`, `astra-mac-native-tests.log` |
| 메타데이터·게시 차단 | `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest -v scripts/release/test_generate_manifest.py scripts/release/test_verify_installer_release.py` | 0, **23회 통과**(고유 메서드 17개; fixture 클래스에서 생성기 테스트 6개 중복 발견). 실제 임시 서명, 모의 GitHub 쓰기 경계. | `python.log` |
| Rust v1 호환 | `release.yml`의 `verify` 잡 Rust 원문으로 `cargo +stable run --quiet --manifest-path "$smoke/Cargo.toml"` | 안정 `v1.2.3`, 프리릴리스 `v1.2.3-beta.1` 각각 0. T2/T6로 생성·검증한 전체 fixture의 5개 archive와 부속 파일 4/1개. 실제 `verify_manifest`로 최종 바이트를 파싱하고 설치 Ed25519 키와 내장 업데이터 키의 중복을 검사했다. `RELEASE_PUBKEYS`는 빈 Phase 1 그대로이며 Phase 2 운영 서명을 증명하지 않는다. toolchain 재설치만 생략하고 설치된 stable을 오프라인 사용했다. | `smoke.py`, `release-smoke-original.sh`, `release-smoke-v0.sh`, `rust-manifest.log`, 태그별 manifest/SUMS |
| Linux 구문·DEB | `bash -n scripts/release/package-linux-deb.sh`; `bash -n scripts/release/test-package-linux-deb.sh`; `sh -n scripts/release/install.sh`; `sh -n scripts/release/test-install.sh`; `bash scripts/release/test-package-linux-deb.sh arm64 0.1.0 /fixtures/0.1.0 0.1.1 /fixtures/0.1.1 /tmp/out` | 모두 0. 실제 ELF/의존성, 로컬 apt 설치·업그레이드, root/비루트의 관리 경로 거부, remove/purge, 사용자 데이터·opt-in 링크 보존. | `linux.sh`, `fixtures-check.log`, `linux-syntax.log`, `linux-deb.log` |
| Linux 설치·위임 | `sh scripts/release/test-install.sh /fixtures` | 0. 비루트 최초 설치/오류 복구, 같은 태그 manifest A/B 거부 시 prefix/config/state/run 쓰기 없음. 실행 중 host로 0.1.0→0.1.1 커밋(`tokens preserved: true`), 별도 0.1.1-beta.1 커밋, 각 바이너리 바이트와 고지 일치. 프리릴리스 CLI의 이전 버전 표시는 근거로 삼지 않았다. | `linux-installer.log`, `linux.exit` |
| Windows 정적/정책 | `xmllint --nonet --noout assets/windows/ddg-agents.wxs`; `python3 check-wxs.py`; `python3 ico-check.py`(G2 증거 도구); `pwsh -NoProfile -NonInteractive -File scripts/release/test-package-windows-msi.ps1 -SignaturePolicyOnly` | 모두 0. WiX 구조, ICO 7프레임(16–256), 모의 서명 상태·게시자 정책. macOS에서 실행한 정책 테스트이지 Windows MSI 실행이 아니다. | `windows-static.log` |
| Actions 구성 | `actionlint -color=false -shellcheck= -pyflakes= .github/workflows/ci.yml .github/workflows/release.yml`; `python3 review-structure.py`; `python3 check-steps.py <standalone-pwsh>`(T6 증거 도구) | 모두 0. 권한·잡 의존성·draft 전용 경계 및 44개 실행 블록(그중 PowerShell 10개) 구문 통과. | `workflow.log` |

승인된 전체 패치 해시, 경로별 해시·모드, 보호 파일 비교: `integrated-state.log`, `integrated-manifest.json`. 재검증용 arm64 fixture 묶음 `v0-arm64-fixtures.tar.gz`(SHA-256 `7e75848c20bbcd9ce941b708f6d03dec6813cc5b4d0bc4122b34fc684bcc84cb`)은 릴리스 산출물이 아니다. 이 실행이 만든 임시 경로 39개만 확인 후 정리했다. 다른 작업의 `/tmp/ddg-*`·`/tmp/astra-*`, 공유 Ghostty SDK, 저장소 `target/`, Docker 서비스는 정리 대상에서 제외했다. 원본 증거는 보존했다(`cleanup.log`, `cleanup-tail.log`). 이 배치가 연 Sol 7개는 전부 종료됐다.

## 미실행·잔여 승인

- **NOT RUN — 플랫폼/실기:** Windows 표준 사용자에서의 MSI 설치·락·복구·제거·ICE, 실제 Azure Authenticode/RFC3161, Windows native 런타임, 실서명 macOS 앱 교체. Ubuntu 24.04 및 Linux amd64 설치 수명주기, 실제 `systemd --user` 매니저, 대화형 PTY를 유지한 교체는 검증하지 않았다. 이전 G1의 Bookworm 전체 3-crate 테스트는 별도 `cli_e2e` 실패가 있었으며 V0의 arm64 설치 수명주기 PASS를 그 전체 스위트의 재통과로 해석하지 않는다.
- **NOT RUN — 운영:** 호스팅 GitHub Actions, 실제 OIDC 권한/보호 환경·태그 정책, 운영 키·서명·공증·업로드. K1(키·핀 설정), K2(운영 서명·태그 push·draft), V1/V2(운영 후보 실기), K3(공개), C2(commit/merge/push) **모두 미수행**. 운영 핀이 없는 배포 스크립트/릴리스 준비는 의도적으로 거부한다.
- 다음 단계는 Neon의 V0 증거 확인과 별도 권한자의 운영 게이트 승인이다. 공개 바이트나 외부 서명 기록은 git revert로 회수할 수 없다. 이 문서는 `FINAL.md`가 아니며 계획은 `docs/plan/windows-linux-installers/`에 유지한다.
