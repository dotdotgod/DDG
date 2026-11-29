# 에이전트 로컬 알림 — 구현 배치 보고 (2026-11-29)

보고 대상: 구현 배치 (`T0–T4` + `T5 자동 게이트`)  
해당 범위 상태: 부분 완료

T0–T4 구현·자동 검증·Neon 리뷰 완료 · 물리 macOS 실기 및 크로스 CI 대기. Neon은 수정본의 기술 적합성을 수락했다. 이 수락은 실제 알림 센터 표시나 릴리스 가능 판정이 아니다.

## 구현 범위와 변경 파일

T0에서 Astra가 `2a3e854` 기준 작업 트리의 기존 차이, 이벤트·설정·아이콘 진입점, GPUI 0.2.2와 두 macOS 타깃을 확인했다. Sol 한 세션(`ses_01m8hd91bqjnhxdbpepbrfmm3n`, `run_generation=1`)이 순차 구현했다. 아래는 **기능 변경 파일**이며 전체 작업 트리 목록이 아니다. 기존 `native/src/main.rs` 수정 위에 패치했고, 동시 작업 중인 `crates/*`, `schema/*` 및 다른 작업자의 변경을 되돌리지 않았다.

| 작업 | 파일 | 구현 결과 |
|---|---|---|
| T1 | `native/src/ui_scale.rs`, `native/src/config_watch.rs` | 잠금 안에서 최신 v2 설정의 토글만 저장. 이전 배율·핀 작성자도 새 알림값을 보존한다. 잘못된 외부 변경·파일 삭제 시 리로드 동작을 검증했다. |
| T2 | `native/src/notifications.rs` (신규) | 같은 세대의 OSC 증거와 seen/활동 시퀀스를 구분한다. OS·토스트·무알림 중 하나를 선택하고, OS 문구와 인앱 미리보기를 분리한다. |
| T3 | `native/src/platform_notify.rs`, `native/src/macos_notify.m` (둘 다 신규), `native/build.rs`, `native/Cargo.toml`, `Cargo.lock` | 번들·권한 검사, OS 응답 디코딩, 별도 인앱 사운드 경로. lock 변경은 `ddg-agents-native`에 기존 `cc 1.11.3` 참조 한 줄뿐이다. |
| T4 | `native/src/main.rs`, `native/src/settings_modal.rs`, `native/src/icons.rs`, `assets/icons/bell.svg` (신규), `native/README.md` | Desktop 이벤트·창 가시성 연결, Settings, 토스트 클릭·닫기·만료, 세대 검증 후 탭 또는 읽기 전용 Peek 이동, GPUI 헤드리스 테스트. |

설계 변경 없음. 기준 계약은 [요구사항 A1–A6/V1–V9](../../../../plan/agent-local-notifications/REQUIREMENTS.md), 시험별 기대값은 [테스트 설계](../../../../plan/agent-local-notifications/TESTS.md)에 있다.

## T5 — Neon 지적 수정 전 독립 검증

Darwin arm64, Rust/Cargo 1.100.0, SDK 27.0, `MACOSX_DEPLOYMENT_TARGET=11.0`, 기존 universal Ghostty VT 사용. DDG 설정·상태·런타임은 임시 경로로 격리하고 스키마 재생성은 끈 상태에서 실행했다.

| 실행 명령 | 관측 결과 |
|---|---|
| `cargo test --locked -p ddg-agents-native` | **184 통과 / 0 실패 / 0 무시 / 0 필터링**. U-01–08, H-01–04에 대응하는 16개 테스트와 기존 테스트가 실행됐다. |
| `cargo clippy --locked -p ddg-agents-native --all-targets -- -D warnings` | 종료 0 |
| `cargo test --locked --workspace` | 저장소 `target/`: **503 통과 / 0 실패 / 1 무시** (32개 결과 요약). 무시는 이미지가 필요한 live Docker/SSH 테스트다. |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | 종료 0. 전이 의존성 `block`, `proc-macro-error2`에 대한 Cargo 미래 호환성 안내만 있었다. |
| `cargo build --locked --release -p ddg-agents-native` | 종료 0 |
| `./target/release/ddg-agents-native --version` / `./target/release/ddg-agents-native --check-vt` | `ddg-agents-native 0.1.0` / `libghostty-vt initialized` |
| `otool -L ./target/release/ddg-agents-native` | 직접 의존성 19/19가 `/System/Library/Frameworks` 또는 `/usr/lib`. UserNotifications·AppKit·Foundation 포함. `/opt/homebrew`, `/usr/local` 각 0개. |

첫 workspace 실행은 `/tmp` 빌드 트리에서 `ut_term_03_probes_holder_path_without_running_candidates` 1건이 실패했다 (`crates/ddg-terminal-server/tests/integration.rs:200`: `holder socket did not appear`). `cargo test --locked -p ddg-terminal-server --test integration ut_term_03_probes_holder_path_without_running_candidates -- --exact --nocapture`로 격리하니 `--bin-path must name a canonical executable file`이 출력됐다. 저장소 `target/`에서 같은 단독 시험 1/1, 이후 전체 503/503 통과. 이를 위해 테스트나 호스트 코드를 수정하지 않았다.

### Intel 교차 빌드 및 양쪽 unsigned 패키징

`rustup target list --installed`에서 `x86_64-apple-darwin`을 확인했다. 아래 명령은 각각 종료 0. Intel 바이너리도 `otool -L` 직접 의존성 19/19가 시스템 경로였다. 두 dry-run은 얇은 Mach-O 아키텍처·의존성을 검사해 unsigned ZIP을 생성했을 뿐 실제 권한을 요청하지 않았다.

```sh
cargo clippy --locked --workspace --lib --bins --target x86_64-apple-darwin -- -D warnings
cargo build --locked --release --bins --target x86_64-apple-darwin
otool -L target/x86_64-apple-darwin/release/ddg-agents-native
cargo build --locked --release --bins
T=/tmp/astra-notif-t5.48phvF
scripts/release/package-macos.sh --platform darwin-arm64 --bin-dir target/release --version 0.0.0-ci --out-dir "$T/dist" --unsigned-dry-run
scripts/release/package-macos.sh --platform darwin-x86_64 --bin-dir target/x86_64-apple-darwin/release --version 0.0.0-ci --out-dir "$T/dist" --unsigned-dry-run
```

## Neon 독립 리뷰 — 수정 1건 및 최종 수락

Neon은 구현 diff와 검증 로그에서 **만료된 대상의 토스트를 클릭하면 안내는 뜨지만 카드는 남는 문제**를 지적했다. Sol은 `native/src/main.rs`에서 현재 토큰이 일치하고 설치 중이 아니면 클릭한 카드만 닫은 뒤 기존 이동·검증 함수를 호출하도록 수정했다. H-02는 실제 `CatalogUpdated`로 대상을 제거한 뒤 카드를 클릭해 **카드 제거 + 안내 표시 + 기존 호스트·룸·탭 선택 유지**를 확인한다. 단독 H-02는 수정 전 1건 실패, 수정 후 1건 통과했다.

**수정 후** Astra가 독립적으로 다시 실행한 범위:

- `cargo test --locked -p ddg-agents-native`: **184 통과 / 0 실패 / 0 무시 / 0 필터링**, 수정 H-02 포함.
- `cargo clippy --locked -p ddg-agents-native --all-targets -- -D warnings`, `cargo build --locked --release -p ddg-agents-native`, `git diff --check`: 각각 종료 0.
- `./target/release/ddg-agents-native --version` → `ddg-agents-native 0.1.0`; `./target/release/ddg-agents-native --check-vt` → `libghostty-vt initialized`.
- `otool -L ./target/release/ddg-agents-native`: 19/19 시스템 경로, 로컬 패키지 관리자 경로 0개. workspace 전체·Intel·패키징은 이 수정 후 재실행하지 않았다.

로컬 증거: `/tmp/astra-notif-t5.48phvF/`의 `main-since-t0.diff`, `repo-workspace.log`, `intel-{build,otool,package}.log`, `neon-fix.diff`, `final-{native,clippy,build,smoke}.log`. Neon이 수정 diff와 수정 후 증거를 확인해 수락한 뒤에만 Sol을 종료했다. 임시 로그·unsigned ZIP은 릴리스 산출물이 아니다.

## 남은 게이트와 다음 단계

- **물리 macOS 사람 실기: NOT RUN / Unverified.** [테스트 설계 §4](../../../../plan/agent-local-notifications/TESTS.md)에 따라 승인된 서명 앱과 격리 세션으로 허용·거부·재허용, 실제 배너·소리·잠금 화면 문구, 최소화·숨김·다른 Space에서 클릭 복원, 비번들 동작을 관측한다. Fake sink나 Intel 교차 빌드가 이를 입증하지 않는다.
- **Windows/Linux CI: NOT RUN / Unverified.** Windows 네이티브와 Linux headless CI를 별도로 수행하고 실제 결과를 기록한다.
- **Developer ID 서명·공증: 미승인 / NOT RUN.** 커밋·`main` 병합·push·태그·릴리스·배포도 승인받거나 실행하지 않았다. 활성 계획은 이동하지 않으며, 미검증 게이트가 남아 있어 전체 완료로 처리하지 않는다.
