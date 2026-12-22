# DDG Browser

DDG의 터미널 또는 에이전트에 자식 세션으로 추가하는 DDG Native 내장 Chromium 브라우저입니다. 별도 플러그인으로 설치하지 않습니다. 현재 [설계 및 검증 기준](docs/DESIGN.md)에 따른 기술 검증 단계이며 설치 가능한 릴리스는 없습니다.

## 원격 탭에서 Browser · Host 열기

연결된 원격 부모 탭에서 **+ → Browser · Host**를 선택하세요. Chromium은 원격 호스트에서 실행되며 화면과 입력은 기존 DDG SSH 또는 Cloud 연결로 전달됩니다. 별도 웹 서버, 공개 포트, 브라우저 플러그인 설치가 필요하지 않습니다. **Service Connection**은 승인한 개발 서버 포트를 내 기기의 브라우저로 연결하는 별도 경로입니다.

Linux x86_64·arm64용 기본 Docker 빌드, 그 빌드로 만든 릴리스 바이너리와 `ddg machine install`의 Linux 빌드에는 Node.js와 Debian Chromium Headless Shell이 포함됩니다. 첫 실행에 다운로드하지 않습니다. 호스트는 glibc 2.36 이상에서 일반 사용자로 실행해야 하며 Chromium 샌드박스에 필요한 비특권 사용자 네임스페이스를 허용해야 합니다. 컨테이너나 OS 정책이 이를 차단하면 Browser · Host가 시작되지 않습니다. 샌드박스를 끄지 마세요.

호스트 바이너리 약 200 MiB와 압축을 푼 런타임 및 라이선스 고지를 저장할 DDG 상태 디렉터리의 실행 가능한 공간 약 450 MiB가 필요합니다. 프로필, 캐시 및 업데이트 준비에는 추가 공간이 필요합니다. 번들이 없는 Cargo 개발 빌드는 기존 개발 런타임 설정을 사용하며, Linux 외에는 Host 런타임이 포함되지 않습니다.

## Native 개발 빌드에서 로컬 Browser 열기

Core 체크아웃에서 Unix용 같은 머신용 Native debug 빌드를 실행하면 `ddg-native` 옆에 Node 22 이상과 8개 JavaScript 모듈을 자동으로 복사합니다. 시스템 Chrome 또는 Chromium이 필요합니다. `DDG_REQUIRE_BROWSER=1`은 번들 누락을 오류로 처리하고 같은 머신용 release 빌드에서도 복사를 활성화합니다. macOS 패키징은 이 번들을 `Contents/Resources`에 포함합니다. 필수 옵션이 없는 개발 빌드는 Node가 없으면 번들을 생략할 수 있습니다.

실행 중인 부모 탭의 **+ → Browser**를 선택하세요. 페이지마다 상단 탭 표시줄과 사이드바에 별도의 Browser 자식 세션이 추가됩니다. 부모당 최대 12페이지를 열 수 있습니다. Cloud의 Service Connection을 명시적으로 선택했다면 새 페이지마다 사용할 TCP 서비스를 선택하고 승인해야 하며 첫 선택이 시작 페이지입니다. 상단 탭 표시줄 또는 사이드바에서 페이지를 선택하거나 닫을 수 있고, 브라우저에 포커스가 있을 때 **Cmd+T**는 같은 부모 아래 새 페이지를 열고 **Cmd+W**는 현재 페이지만 닫습니다. **Ctrl+Tab**과 **Ctrl+Shift+Tab**은 상단 탭 순서대로 전환하며, 숫자 단축키의 터미널 번호는 그대로 유지됩니다. 원격 부모의 기본 경로는 위의 Browser · Host입니다. Node 기반 로컬 창에서는 시작 화면의 입력란에 `http://localhost:3000/` 같은 개발 주소를 넣고 **열기**를 누르거나 일반 주소창에서 탐색하세요. **Background**로 숨긴 뒤 사이드바에서 Browser를 선택하면 모달로 다시 열립니다. **Split**으로 부모와 나란히 보고 경계를 드래그해 크기를 조절할 수 있습니다. ×는 브라우저를 종료합니다. Node 기반 창은 headless Chromium 화면을 사용하고 CLI 미리보기는 별도 창을 엽니다.

macOS arm64에서는 공식 CEF 156 SDK를 `~/.cache/ddg/cef-156-macosarm64`에 풀거나 `DDG_CEF_SDK`로 지정하면 일반 debug 빌드가 `target/debug/ddg-cef`를 자동 생성합니다. 빌드 중 다운로드하지 않습니다. 새 실행에서 로컬 Browser는 번들이 있으면 **CEF**가 기본입니다. `DDG_CEF_LOCAL=0`으로 끌 수 있습니다.

```sh
cd ..  # browser/에서 Core 루트로 이동
DDG_REQUIRE_BROWSER=1 cargo build --locked -p ddg-agents-native --bin ddg-native
# 또는 macOS arm64, 공식 CEF 156 SDK 압축 해제 경로:
scripts/run-cef-local.sh /path/to/cef-sdk
```

CEF 테스트 앱은 별도 임시 디렉터리에 설정·소켓과 실행 파일을 두고 시작합니다. 로컬 부모에서 **+ → Browser**를 열고 주소창에 HTTP(S) 주소를 입력하세요. Browser는 macOS 자식 뷰에서 직접 렌더링합니다. 브라우저 내부에는 별도의 탭 표시줄이 없습니다. 각 자식 세션은 자체 탐색 기록을 유지하며, 페이지 제목은 DDG 화면에만 표시됩니다.

Cloud 및 일반 배포 빌드는 CEF를 사용하지 않습니다.

## Native Chromium pool

Native's Node-backed children share one bundled Node process and one headless Chromium launched on demand. Each child has its own temporary BrowserContext, including a direct local route or its own Cloud service proxy and approvals. Closing a child disposes its contexts; when the last child closes, Native closes the private stdin pipe and the pool exits and removes the temporary Chrome profile. Unexpected engine loss ends existing children rather than replaying their state. CLI previews and CEF are not managed by this pool.

The private pooled protocol opens each channel with `{"remote":true}` or `{"remote":false}`. Native starts a compositor stream when a child becomes visible or resizes: `{"view":{"op":"stream","width":640,"height":480,"captureId":123}}`. The positive JavaScript-safe integer identifies that subscription and is echoed on every `{"view":<BrowserFrame>}` event. `{"view":{"op":"unstream"}}` stops it. Neither command produces a separate acknowledgment in the pool. Selection changes and full-document commits signal `viewInvalidated`. In Background, Native only probes metadata when needed to bind or refresh the A2 scope; probes never capture a JPEG. Explicit agent screenshots still work in Background.

## Host Browser worker (private supervisor pipe)

Run the bundled Node with `host-browser.mjs --host /absolute/dedicated/profile` on the Host. Only the legacy WebRTC path uses `host-browser.mjs --receiver` on the viewing device. The supervisor supplies the Host profile: its parent must exist, and the profile must be a private directory owned by the worker user (the worker can create it with mode `0700`). Never reuse an existing personal Chrome profile. Chrome uses a private debugging pipe and its sandbox; the receiver has a disposable profile. The Host profile keeps Chromium's platform credential backend; cookie persistence across worker restarts depends on that backend being accessible to the Host OS session. On macOS, the persistent worker gives Chrome the OS account's home so Chrome can find the default Keychain. Its cookies and site data still live in the dedicated DDG profile, not in a personal Chrome or CEF profile; no external browser profile is imported or connected. The worker disables Chromium password saving and browsing-history recording for its dedicated profile. This is not a wipe or a sandbox between apps running as the same OS user: site storage, downloads and other traces can still persist.

Both modes emit `{"ready":true}` after launch, then one JSON reply per newline-delimited request, in order. Errors are only `{"error":"unavailable"}`. Host mode accepts `{"view":<encoded BrowserViewOp>}` for navigation/input, stream/unstream, and legacy frame/probe, but not agent or annotation records. Actions and stream commands acknowledge with `{}`; navigation does not wait for the document to finish loading. Spontaneous `{"stream":<BrowserFrame>}` records are serialized with replies and carry the subscription's `captureId`. Legacy frame and probe requests reply `{"view":<BrowserFrame>}`; probes have an empty `jpeg`. Host `target` values are opaque aliases that rotate on document commits, same-document navigation and changes of selection. Use a current frame or probe before issuing further actions. Keep the Host worker's stdin open when Native detaches; EOF terminates the worker and Chrome without deleting the supplied profile.

Current Native uses the existing pinned framed operator connection for local, SSH, and Mesh transports. After acknowledging the start, Host sends latest-only `host.browser_stream` JSON-RPC notifications with `room_id`, `tab_id`, and `view` on the control channel, only to the authorized operator that started the stream. There is no second connection, WebRTC offer, or screenshot-polling fallback. Update the Host and its bundled Browser worker if they do not support the stream.

For compatibility, legacy clients could opt an authorized Mesh viewer into WebRTC: Host `{"rtc":"offer"}` → `{"sdp":"…"}`, receiver `{"rtc":"accept","sdp":"…"}` → `{"sdp":"…"}`, Host `{"rtc":"answer","sdp":"…"}` → `{}`. A reliable ordered data channel in a separate, trusted blank Chrome context sends bounded JPEG chunks keyed by `captureId`. There is no trickle signaling or external STUN/TURN configuration. A frame sent this way has `jpeg:""` and a sibling `rtc:true`; the receiver's `{"rtc":"read","captureId":123}` returns `{"jpeg":"…"}` or an error within one second; any failed read retires that receiver peer and discards late frames. Otherwise Host frames carry inline JPEG. On a missing RTC frame, the supervisor stops RTC and requests a fresh inline frame. SSH uses inline frames only.

The supervisor owns authorization, control leases, private login, agent metadata filtering, and disconnect handoff. Private control restricts DDG access, not access by the Host OS account. Do not expose the pipe or its raw replies to agents. Stop delivering frames as soon as viewing authority ends, including control/privacy changes, revocation, detach, or disconnect. For a legacy WebRTC viewer, also serialize Host `{"rtc":"stop"}` (acknowledged with `{}` after teardown), discard old receiver frames, and close the receiver's stdin. Workers import only the existing `runtime.mjs` and `embedded.mjs` plus Node built-ins.

## Browser annotations

Open a Browser pinned to an eligible foreground agent and select **Annotate**. Click an element, type a comment, and use **Add another** for up to eight marks. Select a numbered marker to edit it or **Remove #…** to discard it. **Prepare copy** captures a fresh snapshot without changing the clipboard. Check the pinned run and sharing scope, then click **Copy to clipboard**. This replaces the clipboard; DDG does not send the annotation, paste into a terminal, or run anything.

In local CEF, the native shield blocks page clicks, drags and keyboard input. It forwards only unpressed pointer motion/leave and scrolling to Chromium; hover and marker layout stay in the isolated top-level document. Hover never requests element metadata or a capture. Only a validated native annotation click can add a mark. Streamed browsers keep the scoped hover path because Native has no local DOM.

The clipboard holds `ddg.browser_annotation.v1` JSON. `annotations` separates numbered `user_request` comments from `untrusted_page_element` metadata; bounds are viewport-relative CSS pixels. `untrusted_page` contains page-provided context. Optional `data-component` and relative `data-source` hints are unverified. Local `assets` lists private PNG paths, with `viewport_asset` and each `asset` naming its file. Paths expire about 15 minutes after preparation while Native runs; expired files left after app exit are removed on the next local preparation. A blocked or unverified copy keeps the draft.

Annotations require an eligible pinned agent and an up-to-date host. In a supported pinned Remote room, **Annotate Remote** in User control copies only comments and untrusted page metadata, never image assets. Annotation output is separate from the protected A2 screenshot API. A Local screenshot includes unredacted visible pixels, potentially including private fields and embedded frames. Markers are limited to eligible top-level elements, never private controls or frame contents. The page URL omits query strings, fragments, credentials and suspect paths, and DOM metadata omits values, text and arbitrary attributes. Keep the Browser tab visible and on the same page and size while preparing and copying. Review before pasting: pasted content can appear in terminal history or on shared screens.

## Embedded Chromium agent inspection and control (A2)

Creating a child Browser lets its current running parent agent inspect and control the active eligible embedded HTTP(S) page on the original Native connection, including in Background and Split. If the parent has multiple Browsers, only its last selected Browser is the target. There are no separate Observe, Control, or Stop buttons. Input acts with the page's signed-in privileges and shows a separate agent pointer. Personal Chrome is not a target, and Cloud service approvals still apply.

Native uses the existing grant/stop lease wire with internal mode `control`, stopping the old lease before binding a fresh one. Tab switches and full document commits (including same-origin loads) rotate the scope and discard stale actions and results. Same-document history changes keep the scope, but stale requests get a safe failure. Nothing carries over to a different connection or parent generation. Older clients stay restricted: `observe` is read-only and an omitted `mode` is pointer-only. Pointer and inspection requests share one increasing sequence. Late queued input expires after one second, and agent input is declined on pages with nested browsing contexts because CDP input is not atomically pinned to a frame. Ordinary user input is unchanged.

- **DOM / CSS:** bounded visible HTML fragments without attributes, short safe element-ID selectors when available, viewport bounds, and selected computed CSS. CSS selectors are limited to simple tag, ID and class selectors with descendant or child combinators. Clipped, covered and private content is omitted. Text is withheld on sensitive pages, after observed sensitive edits, and when the document-start edit watcher was unavailable. The watcher records only whether a sensitive edit occurred, including before the fresh scope binds. Site-published visible text is untrusted and can still contain private information; this is not a general secret detector.
- **Screenshot:** a JPEG rendered by Chromium in a fresh, no-network context from the same scrubbed layout and visible text. It is **not** a capture of the live compositor. Form controls, frames, canvas, images, generated overlays and arbitrary page CSS are not reproduced. This avoids returning original pixels that change between a privacy check and the capture. The user's own viewport still shows the live page.
- **Console / network:** bounded, grant-time main-document metadata only. Console entries report level, argument types, relative time and source coordinates when available; exceptions may include an allowlisted category. They never include message text or stack contents. Network entries correlate requests and responses or failures with an opaque ID, method, resource type, same origin or a cross-origin marker, status/failure category and elapsed time. Credentials, paths, queries, fragments, headers and bodies are omitted. Same-document navigation clears the buffers; a full document or scope change discards them.

## Service Connection으로 개발 서버 열기

서비스 명령이 포함된 새 CLI와 Host, 개인 Cloud 계정의 Mesh 연결이 필요합니다. DDG 세션 밖의 사용자 터미널에서 Core의 `browser/`로 이동한 뒤 실행하세요. 아래 변수에는 대상 머신 ID, 부모 세션 ID, 현재 실행 세대를 넣습니다.

```sh
ddg service ls "cloud:$MACHINE" "$PARENT" "$GENERATION"
# 위 목록에서 TCP 서비스 ID를 골라 SERVICE_ID에 넣습니다.
ddg service browser "cloud:$MACHINE" "$PARENT" "$GENERATION" "$SERVICE_ID" \
  --node "$(command -v node)" --entry "$PWD/service-browser.mjs"
```

첫 서비스의 HTTP 루트를 엽니다. 별도 API 또는 HMR 포트가 필요하면 첫 ID 뒤에 해당 서비스 ID를 추가하세요. 실행할 Node와 브라우저 코드의 출처를 확인하고 승인 화면의 머신·세션·실행 세대·포트를 대조한 후 `approve`를 입력합니다. **신뢰하지 않는 진입 파일을 지정하지 마세요.** 이 파일은 사용자 권한으로 실행됩니다. 브라우저 종료 또는 Ctrl+C로 승인을 회수합니다. 서버가 재시작되면 다시 조회하고 승인하세요.

이 경로는 별도 임시 Chrome 프로필을 씁니다. 개발 서비스는 명시적으로 127.0.0.1에 바인딩한 HTTP·WS만 지원합니다. HTTPS·WSS 개발 서버와 UDP는 차단합니다. 공개 웹은 클라이언트 측 프록시에서 직접 연결하며 사설망은 차단합니다. 실제 두 머신 간 검증은 아직 완료하지 않았습니다.

[두 머신 검증 절차](docs/SERVICE-VALIDATION.md)의 REMOTE 페이지에서 **Check HTTP latency**를 누르면 같은 출처의 요청 12건을 순차 실행합니다. REMOTE 표시와 12/12, p50·p95, 로컬 대체 서버 요청 0건을 기록하세요. 이 값은 브라우저에서 본 지연이며 동시 부하나 순수 Mesh 지연은 아닙니다. 승인 하나가 종료되면 해당 서비스만 차단합니다. Native에서 실행 중인 페이지의 **Services**를 열어 해당 페이지의 권한을 관리하세요. **Approve Service**로 서비스를 추가하고 **Revoke**로 해당 서비스만 철회합니다. 이미 사용한 ID나 포트는 그 창에서 다시 승인할 수 없습니다. CLI는 시작 시 선택만 지원합니다.

## 별도 Chrome 창 미리보기

`node preview.mjs --url http://localhost:3000/`은 로컬 개발 서버를 직접 엽니다. 주소 없이 `node preview.mjs`를 실행하면 두 테스트 탭에서 탭 전환과 한글 입력을 확인할 수 있습니다. 별도 임시 Chrome 프로필을 쓰며 마지막 창을 닫거나 Ctrl+C로 종료합니다. 원격 서비스는 위 Service Connection 명령을 사용하세요.

## 로컬 검증

Node.js 22와 표준 위치에 설치된 Chrome 또는 Chromium으로 `browser/`에서 `node --test --test-concurrency=1 *.test.mjs`를 실행합니다. 별도 npm 설치는 없습니다. 임시 프로필로 격리한 테스트 페이지에서 일반 탐색, A2 제어·정보 정제 및 스크린샷을 확인합니다. URL 정책 테스트는 실제 Mesh 연결을 만들지 않습니다.

From a macOS desktop login with Chrome Safe Storage available, set `DDG_TEST_MACOS_HOST_COOKIE=1` when running `node --test host-browser.test.mjs` to require the fixture's local login cookie to survive a worker restart. Stop if macOS shows a Keychain prompt.

[구현 순서와 Core 계약](docs/TASKS.md)

### Core와 실제 프로세스 검증

`browser/`에서 신뢰하는 개발 체크아웃에서만 실행합니다. Core의 테스트 호스트가 Node와 실제 headless Chrome을 띄우고 모의 부모 종료 이벤트 후 자식 등록과 임시 폴더 정리를 확인합니다. 일반 DDG 실행 시 자동으로 시작되지는 않습니다.

```sh
cd ..
DDG_TEST_NODE="$(command -v node)" DDG_TEST_BROWSER_PEER="$(pwd)/browser/peer.mjs" \
  cargo test --locked -p ddg-agents-host --bin ddg-host browser_launch_real_peer_revokes_and_cleans_up -- --ignored
```

## Core 연동

DDG Core는 자식 세션, 부모 식별·실행 세대 검증, 권한, 설치와 Mesh 전송을 담당합니다. `browser/`는 브라우저 UI와 런타임, 라우팅 정책, A2 관측 데이터 정제를 담당합니다. 기존 RPC/TUI용 v2 manifest는 GUI 앱 등록을 지원하지 않으므로 Core와 등록 계약을 먼저 확정합니다.

통합 워크스페이스의 요구사항 원본: `dotdotgod-agents/docs/plan/browser-app/README.md`.
