# Agents 사이드바 탭 별칭 — T0–T5 구현 및 V1 통합 검증 (2026-11-29)

**G1·G2·G3 Neon 기술/설계 리뷰 PASS(각각 결함 0건). V1 통합 빌드 exit 0, 테스트 442 passed / 0 failed / 1 ignored, exit 0.** V1은 Astra가 실행한 자동 검증이다. 실창·OS 알림 확인이 남아 있어 [계획](../../../../plan/agent-sidebar-tab-name/README.md)은 활성 상태로 유지한다. 최종 완료·배포 보고가 아니다.

## 동작 및 이행

Agents 행은 별칭이 있으면 `rules-sol · Workspace`, 없으면 `Workspace`를 표시한다. 별칭과 프로세스가 갱신하는 라이브 제목(`--title`)은 독립적이다. 별칭은 표시 전용이며 탭 선택, Peek, 계보, 권한을 결정하지 않는다.

`tab_create_name_v1`을 도입하는 릴리스부터 `ddg run pi --new-room --name lab`은 **탭**을 `lab`으로 명명한다. 기존처럼 **룸만** 명명하려면 `ddg run pi --new-room --room-name lab`, 둘 다 명명하려면 여기에 `--name first-tab`을 추가한다. `ddg room create --name` 및 `ddg session move --new-room [name]`은 그대로다. 출시 태그는 지정하지 않았다. 구 Native가 새 호스트 별칭을 잠금 화면에 노출할 수 있으므로 Native를 호스트보다 먼저 또는 함께 갱신해야 한다.

## 배치별 근거

기준 HEAD `2a3e854ff1e88c9c5940ed0de84897f37649d4d3`. 아래 파일 목록과 diff는 HEAD 대비 전체 WIP가 아니라 각 배치 **착수 직전 작업 트리** 대비다.

| 단계 | 구현·검증 결과 | 판정 / 로컬 근거 |
|---|---|---|
| T0 | 수정 52개·미추적 37개·staged 없음. create 구조체·리터럴 위치, 기존 fit/notification WIP, 두 스키마와 lockfile 해시 확인. 구현 소스 쓰기 없음. | 기준 확보 · `/private/tmp/ddg-name-g1.rcWY1l/{status,manifest,calls}` |
| G1: T1 ∥ T2 | 두 create RPC의 선택적 `name`, 같은 연결에서 기능 협상. 구 호스트에 명시 이름(빈 문자열 포함)을 보내지 않고, 무명 요청에는 필드를 생략. 두 내장 매뉴얼에 CLI 이행 및 혼합 버전 주의 사항 반영. Proto 48, transport lib 53 통과. | Neon PASS · `/private/tmp/ddg-name-g1.rcWY1l/g1.diff` |
| G2: T3 ∥ T4 | 호스트는 raw non-null 이름의 권한을 캐시/정제 전에 검사한다. 플러그인·원격 릴레이 제한, 같은 호스트 직접 브리지, 카탈로그 정제 검증. Native는 정규화한 별칭 하나를 행·툴팁·상단 탭·Peek에 사용하고 OS 알림의 자유 입력 별칭 fallback만 제외한다. Host 77 통과; Native 필터 agent_list 15, tab_rename 6, notifications 8, peek 6 통과. | Neon PASS · `/private/tmp/ddg-name-g2.3J7XJ7/g2.diff` |
| G3: T5 | 단일 준비 태스크라 Sol 1명이 파서·실행 경로·e2e를 함께 소유했다. 실제 격리 PTY로 새 룸의 네 조합(룸만/탭만/둘 다/title+룸), 배치와 부모 계보, 이름 필드 양쪽을 확인했다. Named invalid는 생성 없이 실패, unnamed invalid는 기존 fallback, revoked는 기존 오류 전파. 도움말·매뉴얼 일치, CLI 53 통과. | Neon PASS · `/private/tmp/ddg-name-g3.BpwwVB/g3.diff` |

G1–G3의 Astra 독립 로그는 각각 위 diff와 같은 증거 루트의 `astra/`(G1·G3) 또는 `astra-*.log`(G2)에 있다. G3 중 기존 짧은 BG preset 테스트가 한 번 실패했으나 재실행, 최종 독립 실행과 V1에서 통과했다. T5 생성기록과 현재 ID/세대(1)를 대조한 뒤 종료했다. V1 전에 이 계획에서 생성한 Sol 5개가 모두 닫힌 것을 확인했다.

## 구현 변경 파일 — 25개 (6 + 15 + 4)

C1에서 작성하는 이 보고서와 목차 두 곳은 구현 파일 수에 포함하지 않는다.

| 배치 | 파일 (저장소 루트 기준) |
|---|---|
| G1/T1 | `crates/ddg-agents-proto/src/host.rs` |
| G1/T1 | `crates/ddg-agents-proto/src/openrpc.rs` |
| G1/T1 | `crates/ddg-agents-transport/src/client.rs` |
| G1/T1 | `schema/ddg-agents-host.openrpc.json` |
| G1/T2 | `crates/ddg-agents-cli/src/SKILL.md` |
| G1/T2 | `crates/ddg-agents-host/src/SKILL.md` |
| G2/T3 | `crates/ddg-agents-host/src/catalog_store.rs` |
| G2/T3 | `crates/ddg-agents-host/src/cli.rs` |
| G2/T3 | `crates/ddg-agents-host/src/cli/tests.rs` |
| G2/T3 | `crates/ddg-agents-host/src/host_service.rs` |
| G2/T3 | `crates/ddg-agents-host/src/host_service/tests.rs` |
| G2/T3 | `crates/ddg-agents-host/src/hub.rs` |
| G2/T3 | `crates/ddg-agents-host/src/hub/tests.rs` |
| G2/T3 | `crates/ddg-agents-host/src/server.rs` |
| G2/T3 | `crates/ddg-agents-host/tests/bridge_cli_e2e.rs` |
| G2/T3 | `crates/ddg-agents-host/tests/hub_relay_cross_host.rs` |
| G2/T3 | `crates/ddg-agents-host/tests/operator_tab_rpc.rs` |
| G2/T4 | `native/src/agent_list.rs` |
| G2/T4 | `native/src/host_bridge.rs` |
| G2/T4 | `native/src/main.rs` |
| G2/T4 | `native/src/notifications.rs` |
| G3/T5 | `crates/ddg-agents-cli/src/args.rs` |
| G3/T5 | `crates/ddg-agents-cli/src/run.rs` |
| G3/T5 | `crates/ddg-agents-cli/src/session.rs` |
| G3/T5 | `crates/ddg-agents-cli/tests/cli_e2e.rs` |

## V1 — 통합 게이트

macOS 로컬, Cargo/rustc 1.100.0. 저장소 루트에서 `PATH="$HOME/.cargo/bin:$PATH"`, `CARGO_TARGET_DIR="$PWD/target"`, `GHOSTTY_VT_LIB_DIR=/tmp/ddg-vt.t10r26/ghostty-vt.xcframework/macos-arm64_x86_64` 사용. `DDG_UPDATE_SCHEMA`와 라이브 DDG 세션/소켓 환경을 해제했다. 빌드 완료 후 같은 target에서 테스트를 시작했다. 코드·설정·스키마 수정 또는 테스트 재시도 없음.

| 단계 (UTC) | 명령 | exit | 전체 stdout/stderr |
|---|---|---:|---|
| 빌드 03:59:09–03:59:30 | `cargo build --locked -p ddg-terminal-server -p ddg-agents-host -p ddg-agents-cli -p ddg-agents-native` | 0 | `/private/tmp/ddg-name-v1/build.log` |
| 테스트 03:59:39–04:00:56 | `cargo test --locked -p ddg-agents-proto -p ddg-agents-transport -p ddg-agents-host -p ddg-agents-cli -p ddg-agents-native` | 0 | `/private/tmp/ddg-name-v1/test.log` |

| crate | passed | failed | ignored |
|---|---:|---:|---:|
| `ddg-agents-proto` | 48 | 0 | 0 |
| `ddg-agents-transport` | 56 | 0 | 1 |
| `ddg-agents-host` | 77 | 0 | 0 |
| `ddg-agents-cli` | 53 | 0 | 0 |
| `ddg-agents-native` | 208 | 0 | 0 |
| **합계** | **442** | **0** | **1** |

Transport의 `live_docker_exec_sshd_control_takeover_and_restart_restore`는 `ddg-agents-host:test` Docker 이미지를 요구하는 기존 opt-in 테스트라 기본 명령에서 ignored다. 성공 건수에 포함하지 않았다. `ddg-terminal-server`는 빌드 및 통합 테스트의 실제 형제 바이너리이며 별도 패키지 테스트 대상으로 세지 않았다. 원본 종료 코드·집계: `/private/tmp/ddg-name-v1/{build.exit,test.exit,counts.txt}`.

V1 입력 25개 파일의 바이트가 각 Neon 수락 배치의 최종 해시와 일치했다. 빌드/테스트 전후 전체 tracked 및 nonignored untracked 파일 목록·SHA-256과 staged diff도 같았다. C1 문서 쓰기 전 T0 기준과 대조한 보호 파일:

| 파일 | V1 SHA-256 (T0와 동일) |
|---|---|
| `Cargo.lock` | `cf0e11317db2aecbe26ccbf8cc5aa94486bb87427fc7e12b820689fae972c7c8` |
| `schema/ddg-terminal-server.openrpc.json` | `4032bfcfc8fcdb4c69b97b4572d4c4543baeb4f871e048116a1ef98b42231650` |

## 잔여 게이트

- **V2 = NOT RUN (manual macOS GUI & OS notification check pending).** 헤드리스 검증은 좁은 폭에서 실제 픽셀 말줄임/형제 구별이나 macOS 알림 센터·잠금 화면의 실제 표시를 증명하지 않는다. 권한 있는 담당자가 [실기 시나리오](../../../../plan/agent-sidebar-tab-name/TASKS.md)를 격리 환경에서 관찰하고 기록해야 한다.
- **C1은 부분 보고만.** 물리 관찰 전 `FINAL.md` 작성이나 활성 계획의 archive 이동은 하지 않았다. 새 룸 승격은 탭 생성과 별도 RPC다. 실패 시 기존 ID로 확인하며, 자동 재생성/닫기를 하지 않는 경로는 코드로 확인했으나 승격 실패 자체를 강제 주입하지는 않았다.
- **C2 = NOT RUN (commit/merge/push unapproved).** 설치·배포도 하지 않았다. 이 보고는 V2 또는 통합/릴리스 승인을 대신하지 않는다.
