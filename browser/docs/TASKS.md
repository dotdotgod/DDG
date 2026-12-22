# 첫 배포 구현 순서

## 실행 순서

Core의 `docs/plan/browser-app/README.md`, `docs/plan/service-connection/README.md`(SC1~SC16), `docs/plan/plugin-store/README.md`가 기준이다. 아래 R 번호는 기존 작업 식별자다. 기존 B/C 번호는 작업 이력, [설계 §8](DESIGN.md)의 G1~G7은 검토 조건, Service Connection의 F~M은 별도 플랫폼 단계다.

| 순서 | 선행 / 담당 | 산출물과 통과 기준 |
|---|---|---|
| R1 문서 정합성 · 반영 | Core·Browser 계획 | 웹 갤러리와 Built-in 배포를 구분하고 SC1~SC16과 아래 순서를 연결한다. 기능 완료를 뜻하지 않는다. |
| R4 서비스 수명 · 추가 승인과 개별 회수 로컬 검증 완료 | R1 / Browser B4·Core | `service-sdk.mjs`·`proxy.mjs`·실행기에서 서비스별 승인, 철회, 앱 종료를 분리한다. A 철회 후 B·공개 탭은 유지하고 새 ID 자동 승계·요청 재전송은 금지한다. 외부 출처는 승인 창 없이 거부한다. 지원하지 않는 원격 HTTPS/WSS·UDP는 초기에 거부한다. |
| R5 두 머신 실증 · 승인 필요 | R4 / Core·Browser, SC F | [검증 절차](SERVICE-VALIDATION.md)에 따라 별도 승인된 두 머신과 실제 Cloud 임대로 동일 포트 격리, HMR, 재바인딩·철회, 공개 웹 유지, 부하·지연을 측정한다. 환경·결과·정리 기록을 남긴다. 로컬 QUIC·모의 브리지 성공만으로 통과하지 않는다. |
| R6 Native 자식 앱 · 로컬 탐색과 권한 관리 UI 부분 구현 | R5 통과 / Core C1·C2, SC G | 새 탭은 Terminal·Agent만 허용하고 Browser는 자식 메뉴로만 연다. Core가 검증한 패키지·인스턴스·부모 실행 세대에 귀속한다. 승인·철회 UI, 내부 다중 페이지, 한글 입력과 부모 종료·화면 분리를 확인한다. |
| R9 프로필·자동화 | R6 / Browser B3·B6 | 클라이언트별 저장 프로필과 머신별 개발 저장소를 격리한다. 에이전트의 임시·명시 영구 프로필, 단일 쓰기, 인증 CDP 연결과 세대별 회수를 확인한다. |
| R10 승격 제거 | R9 / Core C2 | Native·CLI 및 `host.tab_move`, `host.session_move`, `host.plugin_overlay_promote` 경로를 함께 제거한다. 구버전 직접 호출을 차단하고 기존 데이터 복원·루트 정렬·TUI 최초 생성은 보존한다. |
| R11 설치·출시 | R10 및 R4~R6·R9 검증 / Core C3·Browser | 최초 실행 시 Built-in Browser와 Chromium 설치, 출처·다이제스트 검증, 실패 복구, 업데이트 및 동시 사용을 검증한다. 갤러리 등록이나 Native 검색은 필요 없다. 플랫폼별 회귀·출시 승인을 별도로 기록한다. |

**병렬 범위:** R4의 회수 테스트 설계와 R5 환경 점검표는 병렬로 준비할 수 있다. R5 통과 후 SC G와 H는 서로 다른 파일에서 병렬 진행한다. 같은 실행기·프로토콜·생성 스키마 수정은 단일 작성자가 순차 반영한다. SC I는 H 이후, J/K/L은 각각 G/H/F 이후에 검증한다. 지원이 입증되지 않은 기능은 활성화하지 않는다.

## Core ↔ Browser v1 목표 계약 (구현 범위는 아래 이력 참조)

Core가 검증된 설치 경로에서 시작한 프로세스만 전용 IPC를 상속받는다. 페이지 JS나 외부 manifest에는 노출하지 않는다. 양측의 지원 버전이 겹치지 않으면 시작하지 않는다. v2 RPC/TUI 스키마는 유지한다.

| 방향 | 메시지 | 수락 조건과 결과 |
|---|---|---|
| Core → Browser | open(appInstance, hostId, parentId, generation, mode) | 활성 부모 필수. user는 클라이언트에서, agent는 인가된 호스트에서 실행. 화면 탭은 내부 ID만 생성한다. |
| Core → Browser | attach / detach / close(appInstance) | attach는 같은 소속에서만 허용. detach는 화면만 분리. close는 중복 허용, 권한 회수 후 임시 프로필 정리. 재연결 시 부모와 실행 세대 재확인. |
| Browser → Core | connect({serviceId}) — 앱·부모·실행 세대·Origin은 Core가 검증한 컨텍스트에서 확인 | 승인 대상과 요청 출처를 검증하고 지정된 머신의 한 서비스로만 스트림 발급. 일반 웹 페이지의 임의 내부 접근은 거부. 권한 회수 시 기존 스트림까지 닫는다. |

## 기존 구현·검증 이력 (실행 순서는 위 R 번호 기준)

| ID | 선행 | 소유 범위 / 완료 기준 |
|---|---|---|
| B1 완료 | 없음 | runtime.mjs 및 테스트. 실제 Chrome 임시 프로필·pipe·Target·Page·선택 영역 PNG·종료 검증 |
| B2 완료 | 없음 | policy.mjs 및 테스트. 승인된 TCP 서비스 ID 고정, 포트 단독·별칭·오류 차단, 공개 URL 직접 분류 |
| C1 부분 | G1·G2 리뷰 | `ddg-agents-proto/src/app.rs`에 v1 명령과 부모·실행 세대별 상태 전이 구현. `ddg-host` 내부 등록·부모 종료 시 등록 해제 구현. 사전 승인된 전용 스트림 처리기 구현(4바이트 big-endian 길이 + 최대 4096바이트 JSON). 호스트가 먼저 Open을 보내며 EOF·취소·권한 회수 시 등록 해제. 내부 `launch.rs` → `peer.mjs` 전용 stdio 연결 실측. agent 모드에서 Chrome 빈 페이지 확인 후 peer가 Detach를 보내고 Core가 확인 응답한다. 설치 경로 검증과 제품 호출부는 남음.  Core proto/host: 등록·부모 수명·세대 계약과 위 메시지 경계를 고정. 구버전 거부·v2 회귀 테스트 |
| C2 | C1 | Native: 새 탭/자식 메뉴 분리. 호스트와 CLI의 세 승격 경로 제거, 기존 자료 복원 검증. C1과 같은 소스 순차 편집 |
| B3 부분 | B1, G3 | `node preview.mjs` 별도 창과 `isolation.test.mjs`의 동일 Origin 임시 프로필 격리 검증 구현.  사용자용 Chromium 화면 결합 검증. 두 머신 동일 주소의 쿠키·서비스 워커 격리와 한글 입력 확인. headless 성공은 GUI 채택 근거가 아님 |
| B4 부분 | C1, B2, B3 | `policy.mjs`의 `bindRoute`가 승인된 서비스 ID를 고정한다. CLI·SDK·프록시와 로컬 QUIC·동시 Chromium 격리 검증까지 진행했다. 실제 두 머신 Cloud 임대 검증은 R5에 남아 있다. 원문 호스트 정규화 손실과 DNS 결과 확인. 승인 철회 후 기존 연결과 로컬 우회 모두 차단 |
| B6 | C1, B1 | 에이전트 런타임: 인증된 CDP 연결과 단일 프로필 writer. 부모 종료와 세대 갱신 시 이전 권한 무효화 |
| C3 | C2, B3·B4·B6 | 기본 설치와 패키지 검증·실패 복구. 신규 설치와 업그레이드, 사용자·에이전트 동시 실행을 실제 환경에서 검증 |

검증 시 테스트 머신의 포트·프로필·임시 저장소를 작업별로 분리한다.
