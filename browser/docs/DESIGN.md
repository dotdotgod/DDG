# DDG Browser 설계서 (`browser/`)

- 상태: 설계 초안 (`N1 gen1 turn1`, 설계 지휘자 Neon)
- 확정 요구 원본: `dotdotgod-agents/docs/plan/browser-app/README.md` (`D1-A`, `D2-B`, `D3~D6`, `D8`, `S1~S3`, `B1~B2`, `N1`, `A1~A2`)
- 코드 확인 근거:
  - `dotdotgod-agents/crates/ddg-agents-proto/src/plugin.rs` (`PluginManifest` v2, `deny_unknown_fields`, `PluginActionSpec`은 `Rpc`/`Tui`만 지원)
  - `dotdotgod-agents/crates/ddg-agents-cli/src/mesh.rs` (QUIC preview forwarding 존재, HTTP Origin/CSRF 보호 부재 경고)
  - `dotdotgod-agents/docs/spec/requirements/EXECUTION_LOCATION_AND_SESSIONS.md` (재귀 종료 시 승격·플러그인 소유 세션에서 중단)

---

## 1. 범위 구분 (확정 사실 / 1차 슬라이스 / 비범위)

- **확정 제품 범위**: 개발자가 원격/로컬 에이전트의 작업 결과를 자기 기기의 Chromium 프로필로 확인하고(B1), 원격 부모의 승인된 `localhost`·`127.0.0.1`만 DDG Mesh로 전달한다(N1/D8). 에이전트는 실행 머신에서 전용 Chromium + CDP로 자동화한다(A1/D2-B).
- **1차 동작 슬라이스(격리 테스트 픽스처 전용, 프로덕션 아님)**:
  - Node 22 `.mjs`, 외부 의존성 0.
  - 실제 관리형 Chrome을 `--remote-debugging-pipe` + 전용 임시 프로필로 기동.
  - 독립 모듈 2개: `runtime.mjs`, `policy.mjs`.
  - 목적: 파이프 기반 CDP 제어 가능성과 엄격한 라우팅 정책의 경계 조건을 먼저 실측·고정.
- **내장 탭 관측·제어(A2, 첫 배포 필수)**: Core 내부 명세를 따른다. 자식 Browser를 만들면 현재 실행 중인 부모 에이전트가 활성 내장 HTTP(S) 페이지를 자동으로 관측·제어한다. Background·Split에도 적용되며 별도의 Observe·Control·Stop 버튼은 없다. 입력은 로그인된 페이지의 사용자 권한으로 동작한다. Cloud 서비스 승인과 개인 Chrome 격리는 그대로 유지한다.
- **명시적 제외**: 프로필 동기화/복제, 로그인 연동, 실시간 URL 동기화, DOM 미러링, 상시 영상 전송, 범용 App SDK, 원격 자동 설치 승인.

---

## 2. UX 흐름 (한국어 ASCII)

### 2.1 탭 생성과 자식 앱 추가 (S1~S3, D5)

```text
[+ 새 DDG 탭]                       [현재 세션(Terminal / Agent) ▾]
 ├── Terminal                        ├── + 자식 추가 ──▶ Browser (Built-in)
 └── Agent                           │                   └─ 독립 탭/Room 승격 없음
 (Browser 노출 금지)                 └── 종료(× / ⌘W) ─▶ 귀속 Browser 함께 종료(D1-A)
```

### 2.2 Browser 창·페이지 탭·원격 Mesh 상태 (B1, N1, D5, D8)

```text
┌─ Browser (부모: linux-box / Pi#gen4) ── [프로필: Work ▾] ──────────┐
│ [Tab1: localhost:3000/dash] [Tab2: docs.rs] [+]   (DDG 탭 수 변화 없음)  │
│ ┌──────────────────────────────────────────────────────────────────────┐ │
│ │ 주소: http://localhost:3000/dashboard   [경로: Mesh → linux-box:3000]│ │
│ └──────────────────────────────────────────────────────────────────────┘ │
│ (Mesh 단절 / 미승인 포트 시 배너 — 로컬 동명 포트 우회 절대 금지)        │
│ [! linux-box:3000 연결 차단: Mesh 끊김]  [재연결]  [허용 포트 확인]      │
└──────────────────────────────────────────────────────────────────────────┘
```

---

## 3. 라이프사이클

| 주체 / 이벤트 | 동작 | 보존 / 정리 규칙 |
|---|---|---|
| 최초 실행 설치 (D4) | 기본 플러그인 설치 시 로컬 Browser + Chromium 설치 시작 | 원격 머신 자동 설치 금지 |
| Browser 자식 생성 (S1~S2) | 유효한 부모(Terminal/Agent)와 실행 세대에 귀속 | 부모 없이 생성 불가, 승격 불가(S3) |
| 로컬 창 닫기 / 연결 해제 | 클라이언트 UI 창/뷰만 닫힘 또는 Mesh 분리 | 부모 세션·원격 A1 자동화 유지(D1-A) |
| 부모 명시 종료 (D1-A) | 귀속 Browser 및 해당 세대 CDP 연결 종료 | 사용자 저장 프로필 유지, 미저장 폼 유실 가능 |
| 에이전트 Chromium (A1/D6) | 실행 머신에 전용 프로필로 기동, 허가된 실행 세대만 제어 | 기본 임시 프로필 종료 시 삭제, 명시 영구 프로필만 유지 |

---

## 4. 보안 모델 및 신뢰 경계

신뢰 경계마다 1회 검증하고, 검증된 내부 값은 중복 검사하지 않는다. 모든 정책 판정은 **실패 닫힘(fail-closed)**을 원칙으로 한다.

1. **호스트 세션/승격 경계 (S1~S3)**: UI 메뉴 숨김에 의존하지 않고 `ddg-host`에서 루트 App 생성과 모든 승격(`host.tab_move`, `host.session_move`, `host.plugin_overlay_promote`)을 차단한다.
2. **네트워크 라우팅 경계 (N1/D8)**:
   - 허용 스킴은 `http`, `https`, `ws`, `wss`로 한정. 그 외 스킴(`file:`, `javascript:`, `chrome:`, `data:` 등)은 거부.
   - 원격 부모에서 **원본 호스트가 정확히 `localhost` 또는 `127.0.0.1`**이고 승인 포트이면서 Mesh가 연결된 경우에만 `'mesh'`로 전달한다.
   - `[::1]`, `127.0.0.2`, `0.0.0.0`, `localhost.`, `*.localhost`, 그리고 IPv4 정규화 별칭(`127.1`, `0x7f000001`, `2130706433`, `0177.0.0.1`)은 Mesh로 보내지 않고 차단한다.
   - 미승인 포트·Mesh 단절·권한 회수 시 클라이언트 로컬 루프백(`direct`)으로 폴백하지 않고 차단하며, 기존 연결도 회수한다. 리디렉션마다 재판정한다.
3. **저장소·프로필 격리 (B1)**:
   - 클라이언트 프로필은 기기 로컬 전용이며 호스트 카탈로그나 타 기기로 내보내지 않는다.
   - 동일 클라이언트에서 서로 다른 원격 머신의 `localhost:3000`을 열 때 쿠키·스토리지·서비스 워커가 섞이지 않도록 머신 단위 저장소 파티션을 분리한다.
4. **에이전트 자동화 격리 (A1)**:
   - 사용자 개인 Chrome/프로필을 자동화 대상으로 노출하지 않는다.
   - CDP 제어는 허가된 부모 실행 세대에만 부여하고 종료·권한 회수 시 즉시 무효화한다.
5. **내장 탭 범위 (A2)**:
   - Native는 부모 실행 세대와 원래 연결에 한정해 마지막으로 선택된 Browser 하나의 활성 탭만 대상으로 삼는다. 요청 실행과 결과 전달은 탭·출처·문서 범위를 벗어나지 않는다. 원시 CDP는 제공하지 않는다.
   - 기존 grant/stop 와이어에서 내부 모드는 `Control`이다. 탭 전환 또는 전체 문서 커밋(같은 출처 포함) 시 이전 임대를 종료하고 새 범위를 바인딩한다. 임대가 경합하지 않으며 이전 작업·응답은 폐기한다. 같은 문서 내 이동은 범위를 유지하되 오래된 요청에는 안전한 실패를 반환한다. 구버전 `Observe`와 모드 없는 포인터 전용 경로는 기존 제한을 유지한다.
   - 문서 시작 시 설치되는 격리된 감시기는 민감한 편집 여부만 기록한다. 해당 문서를 처음부터 감시하지 못했거나 민감한 편집이 있었다면 관측 텍스트를 반환하지 않는다. 기존 페이지·이미지·메타데이터 정제 정책은 그대로 적용된다.

---

## 5. 앱 계약 및 Mesh 연동

### 5.1 책임 분리

- **DDG Core (`dotdotgod-agents`)**: 자식 세션 소유/종료 전파, Built-in 출처 검증(B2), 최초 실행 설치 오케스트레이션(D4), Mesh 전송 및 포트 승인 상태, 부모 세션/세대 검증.
- **Native 내장 Browser (`browser/`)**: 브라우저 UI·페이지 탭 관리, 로컬 프로필 관리, Chromium 프로세스·CDP 런타임, 목적지별 라우팅 정책, A2 관측 데이터 정제.

### 5.2 플러그인 등록 계약 (구현 전 제약)

- `PluginManifest`(v2)는 `#[serde(deny_unknown_fields)]`이며 `PluginActionSpec`은 `Rpc`/`Tui`만 지원한다.
- **금지**: v2 manifest에 `apps` 필드를 임의 추가하거나, TUI 승격으로 GUI를 위장 실행하는 행위.
- **원칙**:
  - 클라이언트 GUI 앱은 Native의 **Built-in 앱 레지스트리**에 배포 출처 기반으로 등록한다(외부 패키지 이름으로 덮어쓰기 불가, B2).
  - 에이전트 호스트 측 기능(A1)은 기존 `plugin.toml` v2(`command`, 최소 `capabilities`, `methods`, `plugin.hello`) 계약을 우선 재사용한다.

### 5.3 Mesh 연동 계약 (N1/D8)

- 기존 `mesh.rs`의 단순 TCP 포트 포워딩은 HTTP Origin/CSRF 보호 부재와 호스트/리디렉션 검증 미비로 N1을 단독 충족하지 못한다.
- Browser의 모든 요청(탐색, fetch/XHR, WebSocket/HMR, iframe, 이미지, 워커, 리디렉션)은 요청 단위 인터셉트 계층에서 `policy` 판정을 거친다:
  - `'mesh'`: 부모 머신 ID + 대상 루프백 포트 + 원본 Host/경로 유지 상태로 DDG Mesh 터널 전달.
  - `'direct'`: 클라이언트 직접 네트워크 연결.
  - `'deny'`: 요청 즉시 중단, 클라이언트 루프백 미접속, 실패 사유/재연결 안내 표시.

---

## 6. 1차 동작 슬라이스 계약 (격리 테스트 픽스처 전용, 프로덕션 아님)

이 슬라이스는 전체 Native/Mesh/UI 통합 전 **런타임 제어(CDP pipe)**와 **라우팅 정책(fail-closed)**만 독립 검증하기 위한 최소 단위다.

- **실행 환경**: Node.js 22, ESM(`.mjs`), 외부 npm 의존성 없음(`node:child_process`, `node:fs/promises`, `node:os`, `node:path`, `node:url` 등 표준 라이브러리만 사용).
- **격리 원칙**: 전용 임시 프로필(`mkdtemp`) + 테스트 픽스처 전용 실행. 사용자 프로필·운영 DDG 호스트에 접근하지 않는다.

### 6.1 `runtime.mjs`

- **Export**: `launchChrome(options?) -> Promise<{ send, close }>`
  - 기본 무인자 호출 `launchChrome()`이 동작해야 한다(선택적 `options`는 테스트 픽스처용 `executablePath`, `args`, `timeoutMs` 등 최소한으로 제한; 불필요한 확장 옵션 금지).
- **Chrome 기동 계약**:
  - 실제 Chrome/Chromium 바이너리를 `child_process.spawn`으로 실행.
  - 필수 플래그: `--remote-debugging-pipe`, `--user-data-dir=<임시디렉터리>`, `--no-first-run`, `--no-default-browser-check`, 헤드리스(`--headless=new`).
  - `stdio`: `['ignore', 'ignore', 'pipe', 'pipe', 'pipe']` (fd 3 = Chrome 입력 쓰기, fd 4 = Chrome 출력 읽기).
  - 바이너리 미발견 시 자동 다운로드 없이 즉시 명시적 오류로 실패.
- **CDP 파이프 프로토콜 계약**:
  - 메시지 프레임: UTF-8 JSON + `0x00`(NUL) 구분자. 청크 분할/병합 스트림을 `Buffer` 기준으로 안전하게 파싱한다.
  - `send(method, params = {}, sessionId?) -> Promise<object>`:
    - 단조 증가 정수 `id` 부여. `sessionId`가 주어지면 요청 JSON에 포함(flat target session 지원).
    - 응답의 `result`로 resolve, `error`가 있으면 Error로 reject.
    - Chrome 비정상 종료 또는 파이프 닫힘 시 대기 중인 모든 Promise를 즉시 reject.
  - `close() -> Promise<void>`:
    - 멱등(idempotent). 가능하면 `Browser.close` 시도 후 프로세스 종료 대기, 제한 시간 초과 시 `SIGTERM` → `SIGKILL`.
    - 종료 후 생성한 임시 `--user-data-dir` 디렉터리를 항상 삭제(`rm({ recursive: true, force: true })`).

### 6.2 `policy.mjs`

- **Export**: `route(rawUrl, { remote, services, connected }) -> {action: "direct"} | {action: "mesh", serviceId} | {action: "deny"}`
  - 탐색 후보의 동기 판정이다. 아래 결정표는 action 값이다. 실제 요청은 사용자가 선택할 때 생성한 `bindRoute(selectedUrl, options, companionServiceIds)`의 반환 함수로 매 요청·리디렉션마다 다시 판정한다. 선택한 TCP 서비스와 명시한 추가 서비스만 포트와 ID를 함께 고정한다. 부모·세대별로 분리하고 회수 시 폐기한다. 동일 포트의 새 서비스로 자동 전환하지 않는다.
- **입력 계약**:
  - `rawUrl`: 문자열(비문자열·공백/제어문자 포함·파싱 불가 시 `'deny'`).
  - `remote`: boolean (`true` = 원격 부모, `false` = 로컬 부모; 비boolean 시 `'deny'`).
  - `services`: Host가 검증한 현재 부모 범위의 승인 목록 `{serviceId, protocol, port}[]`. ID는 `svc_<소문자 UUIDv4>`, protocol은 tcp/udp, 포트는 1~65535 정수. ID 중복·TCP 포트 중복·잘못된 항목은 원격 루프백 거부. 공개 웹은 목록과 Mesh 상태에 관계없이 클라이언트 직접 연결.
  - `connected`: boolean (`true`일 때만 `'mesh'` 허용).
- **허용 스킴**: `http:`, `https:`, `ws:`, `wss:`만 허용. 그 외 전부 `'deny'`.
- **엄격한 루프백 판정 (정규화 별칭 차단)**:
  - WHATWG `new URL()`은 `127.1`, `0x7f000001`, `2130706433`, `0177.0.0.1` 등을 `127.0.0.1`로 자동 정규화한다.
  - 따라서 `new URL(rawUrl)`만 검사하면 안 되며, **원본 문자열의 authority host 토큰**을 직접 추출해 대조한다(userinfo `@` 포함 시 원격 루프백 모호성 차단 또는 host 토큰 정확 분리; userinfo 포함 루프백은 `'deny'`).
  - **엄격 허용 호스트**: 원본 host(소문자 변환 없이)가 정확히 `'localhost'` 또는 `'127.0.0.1'`인 경우만.
  - **차단 대상(별칭·비표준 루프백)**:
    - 원본 host는 엄격 허용이 아닌데 정규화된 `url.hostname`이 `127.0.0.1`인 모든 경우(`127.1`, `0x7f000001`, `2130706433`, `0177.0.0.1` 등)
    - 기타 루프백/미지정/서브도메인: `127.0.0.0/8`(`127.0.0.1` 제외), `[::1]`/`::1`, `[::ffff:127.0.0.1]`, `0.0.0.0`, `[::]`, `localhost.`, `*.localhost`
    - 원격 모드(`remote: true`)에서는 위 차단 대상이 `'mesh'`는 물론 `'direct'`로도 빠져나가지 못하도록 전부 `'deny'` 반환.
- **결정표**:

| 조건 | `remote: false` | `remote: true` |
|---|---|---|
| 비허용 스킴 / 파싱 오류 / 잘못된 옵션 | `'deny'` | `'deny'` |
| 엄격 `localhost` 또는 `127.0.0.1` + `connected: true` + 승인된 TCP 서비스 ID 매칭 | `'direct'` | `'mesh'` |
| 엄격 `localhost` 또는 `127.0.0.1` + (`connected: false` 또는 미승인 포트) | `'direct'` | `'deny'` |
| IPv4 정규화 별칭 / `[::1]` / `127.0.0.2` / `0.0.0.0` / `localhost.` / `*.localhost` | `'direct'` | `'deny'` |
| 공개 도메인 / 공개 IP (허용 스킴) | `'direct'` | `'direct'` |

> 원격 모드의 허용 이름은 소문자 `localhost`와 `127.0.0.1` 원문뿐이다. 로컬 부모는 정상 URL을 직접 연결한다. 기본 포트는 HTTP/WS 80, HTTPS/WSS 443이다. 비정상 옵션이나 0번 포트는 거부한다.

---

## 7. 테스트 설계

### 7.1 1차 슬라이스 필수 테스트 (Node 22 `node:test`, 외부 의존성 0)

1. **`runtime.mjs` 스모크 테스트 (Target, Browser, Page)**:
   - `launchChrome()`으로 격리 Chrome 기동 후 임시 프로필 경로 생성 확인.
   - `Browser`: `send('Browser.getVersion')` → `product`/`protocolVersion` 문자열 반환 확인.
   - `Target`: `send('Target.createTarget', { url: 'about:blank' })` 및 `send('Target.attachToTarget', { targetId, flatten: true })` → `sessionId` 획득 확인.
   - `Page`: 획득한 `sessionId`로 `send('Page.enable', {}, sessionId)` + 격리 테스트 픽스처(`data:text/html,...` 또는 테스트 프로세스 내부 일회용 루프백 fixture)로 `send('Page.navigate', { url }, sessionId)` 성공 확인.
   - 오류 전파: 존재하지 않는 CDP 메서드 호출 시 reject 확인.
   - 정리: `close()` 호출 후 프로세스 종료, 임시 프로필 디렉터리 삭제, 재호출(멱등성) 성공 확인.
2. **`policy.mjs` 단위 테스트 매트릭스**:
   - 허용 스킴 4종(`http`, `https`, `ws`, `wss`) × `remote: true/false` × `connected: true/false`.
   - 기본 포트(`80`, `443`)와 명시 포트(`3000`, `5173`, `8080`) 일치/불일치.
   - 엄격 차단 케이스: `[::1]`, `127.0.0.2`, `0.0.0.0`, `localhost.`, `app.localhost`, `127.1`, `0x7f000001`, `2130706433`, `0177.0.0.1`, `[::ffff:127.0.0.1]`.
   - 비허용 스킴(`file://`, `javascript:`, `data:`, `ftp:`, `chrome://`) 및 잘못된 입력(`null`, 빈 문자열, 소수/문자열 포트 `['3000']`, 음수/65536 포트, `services: null`, ID 없는 기존 포트 목록).
   - 단절/미승인 시 `'direct'` 우회 금지(`'deny'` 반환) 확인.

### 7.2 전체 프로젝트 완료 검증 매핑

`dotdotgod-agents/docs/plan/browser-app/README.md`의 완료 기준(내장 배포·세션·프로필·설치/탭·보존·네트워크·격리·단절·부모 종료·자동화·내장 탭 관측 및 제어)은 1차 슬라이스 통과 후 아래 게이트별 통합 테스트로 연결한다.

---

## 8. 확장 프로젝트 설계 리뷰 게이트 (Neon / 보안 / Core 계약)

1차 슬라이스 이후 프로덕션 구현에 들어가기 전, 각 게이트의 산출물이 리뷰 기준(`REVIEW.md`: AI slop 제거, 신뢰 경계 단일 검증, 불필요한 방어적 설계 배제)을 통과해야 한다.

| 게이트 | 대상 | 통과 조건 (진입 전 필수 확인) | 미결정 / 다음 확인 시점 |
|---|---|---|---|
| **G1** 세션·승격 차단 | `ddg-agents-proto`, `ddg-agents-host`, `native`, CLI | `host.tab_move`/`session_move`/`plugin_overlay_promote` → `move_tab_checked` 경로 전수 조사 완료. 기존 저장 승격 데이터 보존 + 신규 승격 차단. `PluginTuiMode::Tab` 호환 유지. | Core 조사 후 확정 |
| **G2** Built-in 등록 계약 | `native`, `plugin.rs` | v2 `plugin.toml` 오염 없이 Native Built-in 앱 등록 및 출처 검증(B2) 확정. A1 호스트 RPC 최소 `capabilities`/`methods` 확정. | Core/Native 설계 리뷰 시 |
| **G3** Chromium 통합·저장소 격리 | `browser/` | **별도 관리 프로세스 vs CEF** 선택 근거·비용 확정. 원격 머신별 쿠키·스토리지·SW 분리 실증. 공개 사이트 로그인까지 머신별 분리되는 경우 UX 영향 사용자 확인. | 1차 슬라이스 이후 엔진 선정 시 |
| **G4** Mesh 요청 인터셉트·회수 | `mesh.rs`, `ddg-agents-transport`, Browser | 주소창 외 fetch/XHR/WS/iframe/워커/리디렉션 전체에 `policy` 적용, 원본 주소 유지, Origin/CSRF 경계, 단절/권한 회수 시 기존 연결 즉시 차단 실증. | G3와 함께 Mesh 설계 리뷰 시 |
| **G6** A1 자동화·프로필 수명 | 실행 머신 호스트/플러그인 | 세대별 CDP 권한 부여·회수, 임시 프로필 정리 vs 명시 영구 프로필 유지, 개인 Chrome 비노출 실증. | A1 호스트 설계 리뷰 시 |
| **A2** 내장 탭 관측·제어 | Native·부모 에이전트 | 로컬·원격에서 자동 관측·입력, Background·Split 및 마지막 Browser 선택 확인. 포인터와 실제 클릭 좌표 일치, 범위 종료 시 즉시 숨김. 탭·전체 문서 전환 후 새 범위만 동작하며 이전 입력·결과는 폐기. 다른 연결·세대 접근 및 구버전 읽기 전용 경로의 입력 차단. | 첫 배포 전 |
| **G7** 최초 실행 설치 | Native 설치기 | 첫 실행 Built-in+Chromium 설치 흐름(D4) 및 실패/재시도 UX 확정. 원격 자동 설치 미수행 검증. | 배포/설치 설계 리뷰 시 |

### 현재 상태 요약 (설계 지휘자 인계)

- **확정 사실**: `README.md` 요구사항(D1-A, D2-B, D3~D6, D8), `plugin.rs` v2 제약, `mesh.rs` 현 상태, 1차 슬라이스 모듈 계약(`runtime.mjs`, `policy.mjs`).
- **실행 순서**: §6~§7의 초기 검증은 구현 이력이다. 현재 작업은 [구현 순서](TASKS.md)를 따르며 SC1~SC16과 대조한다.
- **구현 보류 항목**: G1~G7 영역은 각 게이트 설계·보안 리뷰 통과 전 구현 착수 금지.
