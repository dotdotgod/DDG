# 플러그인 시스템 1–3단계 — 구현 배치 결과

**보고 대상: 구현 배치 · 2026-11-29 18:03 KST · 배치 범위 완료, 제품 전체 판정은 부분 완료.** R0와 I1–I10은 Neon 구현 리뷰 승인을 받았다. Batch 7에서 UT-01..08을 포함한 7개 크레이트 회귀, 로컬 실바이너리 V1/S1, 구형 wire V4/S4, V5 의존성·Windows 크로스 컴파일을 확인했다. **V2/S2와 V3/S3는 NOT RUN**이다. 이 문서는 출시 승인이나 `FINAL.md`가 아니다.

[활성 계획](../../../../plan/plugin-system/README.md) · [요구사항/Q1–Q6](../../../../plan/plugin-system/REQUIREMENTS.md) · [데이터 설계](../../../../plan/plugin-system/DESIGN_DATA.md) · [UX 설계](../../../../plan/plugin-system/DESIGN_UI.md) · [검증 계약](../../../../plan/plugin-system/TESTS.md) · [태스크·의존관계](../../../../plan/plugin-system/TASKS.md) · [독립 보안 리뷰](../../../../plan/plugin-system/SEC_REVIEW_ASTRA.md) · [계획 당시 판정](PLANNING.md)

## 범위·순서·역할별 결과

| 순서 | 구현 및 산출물 | 검증·판정 |
|---|---|---|
| R0 → I1 ∥ I2 | dirty tree와 인가·호출부 확인. `ddg-agents-proto` 공용 manifest/wire/OpenRPC, `ddg-agents-update`의 HTTP 없는 `archive` feature와 패키지 해시 | UT-01, UT-02, 스키마 동기, host 의존성 검사 |
| I3 ∥ I4 | `ddg-terminal-server` Core/Holder 최종 spawn까지 `NoSessionBridge`; `ddg-agents-host/src/plugin_store.rs` 동결 사본·CAS·tombstone·제한적 GC | UT-02..04. 미지원 Holder에서 plugin PTY만 거절 |
| I5 → I6 ∥ I7 | 물리적으로 분리된 `host-admin.sock`, 연결 상한 8·본문 64 MiB, 무기동 helper, 공통 restart 락. 호스트 2-lane·8:1 공정성·가시 projection·배지 소유권. 로컬 CLI와 `visible_demo/` | UT-03..05, 실바이너리 S1 |
| I8 | `plugins_v1`, 별도 framed snapshot/배지/액션·오버레이 RPC, transport 연결별 구독. live OpenRPC에 공개 7개만 노출 | UT-05/06 및 UT-08 서버 CAS. Batch 5 proto/host/transport 240 통과, 1 ignored. Neon 승인 |
| I9 ∥ I10 | `native/src/plugin_ui.rs`와 HostBridge/메뉴/설정 경로. CLI 공개 릴리스 검증과 `transport/src/remote_plugin.rs` 고정 핀 SSH helper | 별도 Cargo 타깃. Batch 6 native 222 통과, CLI/transport/update 174 통과·1 ignored. Neon 양쪽 승인 |
| Batch 7: V1, V4, V5 | 별도 로컬 호스트 두 대(서로 다른 소켓·디렉터리)의 시나리오 및 통합 회귀, 배치 보고와 인덱스 | 아래 관측값. V2/V3의 대체 시험이 아님 |

Neon은 설계·기술 리뷰, Astra는 실행 리드·독립 재검증·보고, 직계 Sol은 할당된 구현과 단위 시험을 담당했다. I8 이후에만 I9/I10을 병렬로 열었다. 두 구현 모두 Batch 6 **live tree**에서 검증했고, 외부 `main.rs` peek-end 작업이나 `cli/src/update.rs`를 대체한 격리 소스가 아니다. 승인된 I8/I9/I10 Sol은 세대 확인 후 종료했다. Batch 7에서 제품 소스나 타 작업의 WIP는 수정하지 않았다.

## 확정 설계·대안·영향

- **구조체 직접 확장(I1/I3/I8):** 기존 `TabRecord`에 선택적 `plugin_origin`을 두고 일반 탭은 필드를 직렬화하지 않는다. spawn 정책은 Core/Holder의 요청 구조체를 거쳐 최종 PTY까지 전달한다. 별도 버전의 카탈로그나 구 `HostEvent`에 플러그인 알림을 섞지 않았다. 새 기능 광고와 실제 구독은 별개다. UT-06과 S4가 일반 탭과 origin 탭의 서로 다른 호환 조건을 확인했다.
- **경로 겹침 및 `stg_` GC(I4):** 플러그인 소스·저장·런타임 루트가 같거나 상하위로 겹치는 경우 작업을 거부한다. staging 디렉터리 전체 삭제 대신 호스트 소유 stage 식별·잠금/동일성 확인으로 정리 범위를 한정한다. 이름이 `stg_`로 시작한다는 이유만으로 삭제하지 않는다. `ut02_overlapping_plugin_roots_do_not_create_tighten_or_delete`, `ut02_runtime_overlap_blocks_discovery_staging_and_cleanup`, `ut02_stage_gc_preserves_active_unknown_and_replaced_entries` 통과.
- **TUI Tab 목적지(I9, Batch 6 Neon 확정):** Room/Tab scope는 활성 가시 룸에 생성한다. Host scope는 `scope_room_id=None`을 유지하고 호스트가 반환한 실제 `(room_id, tab)`으로 포커스를 전환한다. 활성 룸을 scope로 위조하거나 암묵적 `tab_move`·proto/RPC 확장을 하지 않는다. `ut08_host_scope_visits_actual_returned_tab_without_room_scope` 통과.
- 실행 모델은 Q1–Q6의 **신뢰된 코드 + 명시 승인**이다. 모바일은 기존 TUI 관찰만, 원격 쓰기는 단일 핀 SSH만 대상으로 한다. 비신뢰 코드 샌드박스, 동기 veto, 소스 빌드, CI 일괄 승인, `-H all`/컨테이너 설치는 범위 밖이다.

## V5 — 명령과 결과

`HEAD 2a3e854` 위의 미커밋 live tree, macOS 26.6.2 `aarch64-apple-darwin`, rustc 1.100.0. 테스트 프로세스에서 관리 세션의 `DDG_*`를 제거한 뒤 private 임시 `DDG_STATE_DIR`, `DDG_RUN_DIR`, `DDG_CONFIG_DIR`, `DDG_PLUGINS_DIR`를 지정했다. `PATH="$HOME/.cargo/bin:$PATH"`, `GHOSTTY_VT_LIB_DIR=/tmp/ddg-vt.t10r26/ghostty-vt.xcframework/macos-arm64_x86_64`.

```sh
cargo build --locked --offline -p ddg-agents-cli -p ddg-agents-host -p ddg-terminal-server
cargo test --locked --offline -p ddg-agents-proto -p ddg-agents-update -p ddg-agents-transport -p ddg-terminal-server -p ddg-agents-host -p ddg-agents-cli -p ddg-agents-native
cargo tree --locked --offline -p ddg-agents-host
cargo tree --locked --offline -p ddg-agents-host -i reqwest
cargo check --locked --offline --target x86_64-pc-windows-gnu -p ddg-agents-update --no-default-features --features archive --tests
cargo check --locked --offline --target x86_64-pc-windows-gnu -p ddg-terminal-server --tests
cargo check --locked --offline --target x86_64-pc-windows-gnu -p ddg-agents-host --bin ddg-agents-host
```

| 크레이트 | passed | failed | ignored |
|---|---:|---:|---:|
| ddg-agents-proto | 64 | 0 | 0 |
| ddg-agents-update | 47 | 0 | 0 |
| ddg-agents-transport | 61 | 0 | 1 |
| ddg-terminal-server | 45 | 0 | 0 |
| ddg-agents-host | 116 | 0 | 0 |
| ddg-agents-cli | 66 | 0 | 0 |
| ddg-agents-native | 222 | 0 | 0 |
| **7개 합계** | **621** | **0** | **1** |

`cargo build`·`cargo test`와 Windows `cargo check` 세 건 모두 exit 0. 중첩 자식 테스트의 별도 `1 passed; 34 filtered out` 행은 이중 합산하지 않았다. ignored는 `ddg-agents-host:test` Docker 이미지가 필요한 `live_docker_exec_sshd_control_takeover_and_restart_restore`. 정방향 tree는 `ddg-agents-host v0.1.0`에서 정상 해석됐고 `reqwest` 행 0개. 역방향은 exit 101 `package ID specification 'reqwest' did not match any packages`: 앞의 정방향 성공과 대조한 **의존 경로 없음**이다. 기존 test helper 미사용 및 `block`/`proc-macro-error2`의 future-incompatibility 경고가 있었으나 실패·추가 skip은 없었다.

| 시험 | 이 실행에서 확인한 근거 |
|---|---|
| UT-01/02 | v1/v2 manifest·중복/경로 거부·OpenRPC schema 동기; 추출·트리 해시 golden vector, cold-start 손상 및 경로 겹침/GC |
| UT-03/04 | 동결 사본·구 descriptor 해제·다른 이름 병행 CAS·실패 후보 reap/기존 활성 복구; `security_negative_boundaries` 7/7, 실제 peer/NoSessionBridge·구 Holder·projection·배지 자기 소유권 |
| UT-05/06 | admission/8:1 공정성·마지막 overflow·FIFO/세대 보호; overlay 동시 open·승격 후 지연 close·orphan; `ut06_real_legacy_catalog_and_plugin_stream_are_isolated_with_badge_cleanup_and_readonly_tui` 및 재접속 캐시 폐기 |
| UT-07/08 | 자격증명 미전송·자산 결합/redirect 제한·승인 전 무전송·`commit_uncertain`·XDG 핀 불일치(격리 fixture); host 대상/세대 CAS, native 키/IME·A→B→A·late lease·배지·재구독 포함 신규 UT-08 7개 |

## V1/S1 — 실제 로컬 운영자 경로: PASS

`target/debug/{ddg,ddg-agents-host,ddg-terminal-server}`를 사용했다. 임시 HOME·state/run/config/plugins에서 holder → core → `ddg-agents-host serve` 순서로 시작했다. 관리 CLI는 격리 PTY의 승인 프롬프트를 읽고 지정 fixture에만 답했다. 아래 명령의 `<dev>`/`<visible_demo>`는 임시 사본이다.

| 실행 | 실제 관측·양성 대조 |
|---|---|
| `ddg --json -H local plugin ls` → `plugin trust frozen` | 수동 배치 `unapproved`, 해당 백엔드 PID **0**. trust 프롬프트 대기 중 원본 echo를 `MODIFIED-ORIGINAL`로 수정한 뒤 승인. 실행 PID `32051`의 응답은 원래 동결 사본의 `FROZEN-ONLY`. |
| `plugin link <dev>` 비TTY → PTY 승인 → `ddg --json -H local plugin call ext.demo.echo --params '{"text":"v1"}'` | 비TTY `approval_required`, demo PID **0**. PTY 승인 후 `{"echo":"v1"}`. 소스 변경 후 `plugin reload demo`에서 `{"echo":"v2:ok"}`. 백엔드 PID `32067→32078`, 같은 대조 셸 탭의 실제 PID **`32072→32072`**. |
| manifest 단독 변경 후 `plugin reload` | demo에 `host_write`를 추가한 경우와 v2 사본의 선언 TUI `argv`만 바꾼 경우 모두 `approval_required`. 기존 승인 인스턴스의 응답/ready 보존. |
| `plugin link <visible_demo>` → `plugin call ext.visible_demo.state` → `plugin unlink visible_demo` / `plugin unlink demo` | v2 예제의 임시 사본에 수신 기록만 추가해 원시 envelope 대조. 가시 룸/탭 생성·탭 종료 활동(`done`)·숨김 탭 생성·후속 가시 탭을 차례로 발생시켰다. 후속 가시 탭까지 도달했을 때 **10개** envelope(초기 resync 포함), 숨김 룸/탭 ID 일치 **0개**. unlink 후 두 원본 디렉터리의 4개 파일 바이트 불변. |

## V4/S4 — 실제 구형 wire 관찰: PASS

S1과 별개의 state/run/config/plugins·호스트에서 운영자 연결로 `ui_badge` 승인 fixture의 가시 `ActionTui{Tab}`과 `ready` 배지를 먼저 만들었다. **구형 연결**의 RPC 전체는 `hello` → `host.catalog_subscribe` → `host.tab_attach`(readonly) → `host.tab_claim_control` → `host.tab_release_control`. `host.plugin_subscribe` 등 플러그인 RPC 호출 **0**. 배지 갱신과 대조 이벤트 생성은 별도 운영자 연결만 사용했다.

- `git archive HEAD crates/ddg-agents-proto`로 추출한 **기준 커밋 `2a3e854`의 Rust `CatalogSubscribeResult` 디코더**를 임시 빌드했다. 같은 응답에서 일반 탭 필드가 그대로였고, 기원 탭은 구 모델에 없는 `plugin_origin`만 제외하고 모든 기존 필드가 일치했다. 전용 탭의 실제 PTY DATA에서 `B7-VISIBLE-TUI`를 읽었다.
- Observer에서 보낸 입력·resize는 대상에 반영 **0건**. `43×12` 요청 뒤에도 `pty.list` 실측 **100×24**. 같은 연결이 claim한 뒤 보낸 대조 입력만 수신 파일에 **1줄** 기록됐다. release 후 배지를 `changed`로 바꾸고 일반 탭의 활동도 발생시켰다. 구형 연결에는 **기존 알림 8건**, 신형 플러그인 이벤트 **0건**, 알 수 없는 채널 **0개**였다. 관측 메서드: `host.catalog_changed`, `host.tab_activity_changed`, `host.tab_control_changed`, `host.external_input`. 끝에 채널을 detach했다.
- 초기 임시 검증기의 숨김 room ID 추출(`TabCreateResult`에는 room ID가 없음)과 기존 control/external-input 알림 허용 목록을 바로잡고 새 격리 환경에서 재실행했다. 구 코드가 처리하는 메서드는 기준 커밋과 대조했다. 제품 변경이나 플러그인 알림 허용으로 통과시킨 것이 아니다.

## 승인·정리·남은 위험·다음 착수점

- **실행 승인과 복구:** Batch 7 요청이 허용한 로컬 fixture에서만 trust/link/reload/unlink 및 제어권 변경을 실행했다. 기존 제품 세션이나 사용자 소스에는 실행/종료/교체를 하지 않았다. 각 시나리오의 탭·데몬·자식 PID를 추적해 정리했다. 최종 S1은 추적 9개, S4는 7개, 두 실행 모두 잔여 PID **0**. 재시도용 fixture, 임시 구형 디코더·검증 타깃과 임시 디렉터리도 삭제했다. 결과를 재현하려면 같은 격리 조건에서 새 승인·새 세션을 사용해야 한다.
- **NOT RUN:** V2/S2 macOS 실제 창(키·IME·VoiceOver·실제 포커스/lease), V3/S3 실제 공개 GitHub Release + 핀 SSH 대상 쓰기, Windows 실기(DACL/ConPTY·실제 spawn/해시), [모바일 계획](../../../../plan/mobile-client/TESTS.md)의 Android/iPhone/iPad 실기. headless, Windows 컴파일, fake SSH, wire 관찰은 각 실기 PASS가 아니다. 같은 UID 실행은 OS 샌드박스가 아니며 해시는 게시자나 외부 PATH 인터프리터를 인증하지 않는다.
- **다음 착수 조건:** S2의 실제 창과 S3의 공개 테스트 릴리스·핀·소유 테스트 호스트 및 별도 쓰기 승인을 확보하면 해당 게이트를 수행한다. 결과와 미검증 OS/모바일 경계를 대조한 뒤에만 제품 전체 판정 및 별도 최종 보고가 가능하다.
- **아카이브·머지:** 현재 문서는 `docs/archive/report/2026-11-29/plugin-system/BATCH_I1_I10.md`이며 [보고 목차](README.md)와 [활성 계획](../../../../plan/plugin-system/README.md)에 연결한다. 활성 계획을 archive로 이동하지 않았다. `git commit`, `git push`, `main` 머지, 릴리스 발행 **미수행**(머지 커밋 없음).
