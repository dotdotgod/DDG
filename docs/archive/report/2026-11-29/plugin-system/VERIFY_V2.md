# 플러그인 시스템 `V2/S2` macOS GPUI 실창 검증 보고서

[보고 목차](README.md) · [구현 배치 보고서](BATCH_I1_I10.md) · [V3/S3 원격 SSH 검증 보고서](VERIFY_V3.md) · [활성 계획](../../../../plan/plugin-system/README.md)

- **작성일:** 2026-11-29
- **환경:** macOS arm64 실제 GPUI 창 (`./target/debug/ddg-agents-native`, 격리 스택 `/tmp/ddg-v2-s2`, 기존 `~/.config/ddg/` 무영향)
- **검증 방법:** `CGEvent` 실제 키 입력 + `screencapture -l <wid>` Retina 창 캡처 시각 판독 + 격리 호스트 `ddg session ls/read`·`plugin ls/call`·PID 교차 검증
- **검증 판정:** **`V2/S2` PASS (5/5 전 항목 + `⌘Q` 재접속 생존 확인)** · 사후 정리 완료(격리 잔여 PID `0`, `/tmp/ddg-v2-s2` 삭제)

---

## 1. 항목별 실제 검증 결과

| 항목 | 수행 동작 | 시각 및 호스트 교차 검증 결과 | 판정 |
|---|---|---|---|
| **1. 선언형 배지 & 비색상 식별** | `S2-Main` 첫 탭(`Blocked` 상태)에 `s2_demo` `check` + `S2-OK` 배지 표시 | 상단 탭바(`1 >_ sh ! check S2-OK x`)와 좌측 `Agents > Needs Attention`(`>_ S2-Main 1h ! check S2-OK`) 모두 기본 `!` 배지를 가리지 않고 아이콘·라벨 텍스트가 나란히 표시됨. `Reload`로 세대(`gen 1 → 2`) 교체 시 구 세대 배지 자동 소멸 확인. | **PASS** |
| **2. 단축키 보호 & 팔레트 (`⌘⇧K`)** | `⌘⇧P`, `⌘T`/`⌘W`, `⌘⇧K` 입력 | `⌘⇧P` → 기존 `Launch Agent` 모달 정상 열림(`Plugin Commands...` 항목 포함). `⌘T` → 기본 새 탭 생성(`sessions 2 → 3`), `⌘W` → 닫힘(`3 → 2`). `⌘⇧K`(`postToPid`) → **Plugin Commands** 팔레트 열림, `S2 Conflict Cmd+T`·`S2 Conflict Cmd+Shift+P`에 **`[충돌·팔레트]`** 표시 및 `↑↓`/`Enter` 실행 정상 확인. *(참고: 전역 HID tap 레벨에서는 macOS/타 앱 전역 단축키가 `⌘⇧K`를 선점할 수 있으나, 앱으로 전달된 `⌘⇧K`는 정상 동작함)* | **PASS** |
| **3. Overlay TUI · Env 격리 · `Esc` vs `Shift+Esc` · 승격 · `⌘⇧W`** | `⌘⇧G` 실행 → `Take Control` → `Esc` → `Shift+Esc` → `⌘⇧G` 재부착 → `Open as Tab` → 신규 Overlay `⌘⇧W` → `Enter` | ① `⌘⇧G`로 `ses_01m8ked6ca1v7ccdv5t7x6ywb1`(PID `18708`) Overlay 열림, 화면 출력 `Leaked bridge/session env count: 0 ([])` 확인. ② `Take Control` 후 `Esc` 입력 시 Overlay 유지 + TUI 내부 `[ESC RECEIVED BY TUI]` 출력(`session read` 교차 확인). ③ `Shift+Esc`로 detach(포커스 복귀, `PID 18708` 생존) → `⌘⇧G` 재실행 시 중복 생성 없이 동일 `PID 18708` 재부착. ④ `Open as Tab` 클릭 시 `Background` → 가시 룸 `S2-Main` 탭 `2`로 승격. ⑤ 2번째 Overlay(`ses_01m8kefazw0z01neden41myxqa`, PID `19930`)에서 `⌘⇧W` → 인라인 확인바 `Terminate this TUI process? Cancel (Esc) Terminate (Enter)` 표시 → `Enter` 확인 시 `PID 19930` 즉시 종료·reap(`alive=NO`). | **PASS** |
| **4. 전용 Tab TUI & `⌘Q` 생존** | 팔레트에서 `S2 Dedicated Tab TUI` 실행 → `⌘Q` 종료 → 격리 `ddg-agents-native` 재기동 | `ses_01m8keh2v30fm2300p4z0773yf`(PID `20994`, `Leaked bridge/session env count: 0 ([])`)가 `S2-Main` 탭 `3`으로 생성. `⌘Q`로 앱 정상 종료(`exit 0`) 후에도 승격 탭(`PID 18708`)과 전용 탭(`PID 20994`) 모두 호스트에서 `running` 유지. 재기동(`PID 21318`) 후 탭 `1·2·3`과 배지가 그대로 복원됨. | **PASS** |
| **5. `Settings > Plugins` · `Reload` / `Revoke`** | `⌘,` → `Plugins` 탭 → `Reload` → `Revoke` → `Revoke trust?` 확인 | `s2_demo v0.1.0 · Running`(`link:/private/tmp/ddg-v2-s2/dev-s2`, `Capabilities: HostRead, UiBadge · Methods: 2 · Actions: 5`) 표시. `Reload` 클릭 시 `ext.s2_demo.ping` 세대 `gen: 1 → 2` 증가 및 `Plugin settings updated` 표시. `Revoke` 클릭 시 2단계 확인(`Revoke trust? Cancel Revoke`) 노출 → 확인 클릭 시 `s2_demo v0.1.0 · Revoked` (`Methods: 0`, `Copy CLI command` 안내) 전환 및 `plugin ls` `status: "revoked"` 교차 확인. | **PASS** |

---

## 2. 사후 정리 및 미수행 경계

- **정리 완료:** 재기동 창(`PID 21318`) `⌘Q` 종료, 격리 `host`/`core`/`holder` 및 테스트 PTY 전체 종료, `/tmp/ddg-v2-s2` 삭제(`stray_v2_s2_procs=0`, `v2_s2_dir_exists=NO`).
- **여전히 미수행 (`NOT RUN`)인 외부 경계:**
  - 실네트워크 공개 GitHub Release `ddg plugin install <owner>/<repo>@<tag>` (로컬 HTTP fixture `UT-07`로만 검증)
  - Windows 실기 (`ConPTY` / DACL) 및 모바일 실기 ([docs/plan/mobile-client/TESTS.md](../../../../plan/mobile-client/TESTS.md))
  - 원격 `git push` 및 릴리스 발행
