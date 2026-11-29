# 플러그인 시스템 `V3/S3` 원격 SSH 검증 보고서

[보고 목차](README.md) · [구현 배치 보고서](BATCH_I1_I10.md) · [활성 계획](../../../../plan/plugin-system/README.md)

- **작성일:** 2026-11-29
- **대상 호스트:** `dotdot-embedding` (`Ubuntu Linux x86_64`, `glibc 2.43`, pinned `host_id: e0328c023add97f711d9019b9d1ace84`)
- **검증 판정:** **`V3/S3` PASS (수동 플러그인·pinned OpenSSH `plugin-admin`·비토큰 TUI·철회 후 재시작 차단·무쓰기 대조군)** · **실네트워크 공개 GitHub Release `ddg plugin install`은 합의에 따라 `NOT RUN`** · **`V2/S2` macOS 실창 확인은 진행 중**

---

## 1. 무쓰기 차단 대조군 (`PASS`)

| 대상 | 실행 명령 요약 | 실제 결과 |
|---|---|---|
| Docker 컨테이너 (`compassionate_wright`) | `ddg --json plugin reload/install -H compassionate_wright` | `rc=1`, `container_plugin_install_unsupported` ("manage container plugins in the image, not in place"), 원격 쓰기 0건 |
| 다중 호스트 (`-H all`) | `ddg --json plugin reload demo -H all` | `rc=1`, `multi_host_write_unsupported` ("plugin management requires exactly one host"), 원격 쓰기 0건 |
| 구형 `0.1.0` 원격 호스트 (`dotdot-embedding` 배포 전) | `ddg --json plugin reload demo -H dotdot-embedding` | `rc=1`, fail-closed (`unavailable`), 원격 쓰기 0건 |

---

## 2. Linux `x86_64` 배포 및 `plugin-admin inspect-readonly` 검증 (`PASS`)

- `docker buildx build -f docker/Dockerfile --platform linux/amd64 --target binaries`로 `ddg-agents-host`(7.4 MB)·`ddg-terminal-server`(4.0 MB)를 빌드하여 `dotdot-embedding:~/.local/bin/`에 원자적 교체(기존 바이너리는 `.bak.20261129`로 백업 유지, 사용자 요청에 따라 검증 후에도 신규 플러그인 지원 바이너리 유지).
- **실제 SSH `plugin-admin inspect-readonly` 결과:**
  1. 정상 pinned `expected_host_id` (`e0328c023add97f711d9019b9d1ace84`): `rc=0`, `{"host_id":"e0328c023add97f711d9019b9d1ace84","old_state":{"kind":"absent"}}`.
  2. 불일치 `expected_host_id` (`0000...0000`): `rc=1`, `host_id_mismatch` (`-32005`).
  3. 정지/미존재 상태 디렉터리(`/tmp/ddg-r4-stopped`, R4): `rc=1`, `host_not_running` (`-32004`), `dir_exists=NO` (데몬 자동 기동 0건, 디렉터리 생성 0건).

---

## 3. 실환경 발견 버그 및 수정 (`V3-FIX-1`, 커밋 `370a81d` 포함)

- **발견 결함:** `crates/ddg-agents-transport/src/remote_plugin.rs::PinnedPluginSsh::helper()`가 비대화형 OpenSSH에서 `$HOME/.local/bin`을 `PATH`에 포함하지 않고 `ddg-agents-host plugin-admin`을 호출해 Ubuntu 등 표준 Linux SSH 호스트에서 `rc=127` (`command not found`)로 실패.
- **조치 (Pi Astra `high` → Pi Sol `medium` → Neon 리뷰 승인):**
  - `crates/ddg-agents-transport/src/remote_plugin.rs`: `dial.rs::REMOTE_CONNECT_COMMAND`와 동일하게 `sh -c 'PATH="$HOME/.local/bin:$PATH"; p=$(command -v ddg-agents-host 2>/dev/null) || p="$HOME/.local/bin/ddg-agents-host"; [ -x "$p" ] || { echo "DDG_HOST_NOT_INSTALLED" >&2; exit 127; }; exec "$p" plugin-admin {operation} --expected-host-id {id}'` 패턴으로 통일하고, 정확한 마커 줄 `DDG_HOST_NOT_INSTALLED`를 `DialErrorKind::HostNotInstalled`로 분류.
  - `crates/ddg-agents-cli/tests/support/plugin_release.rs`, `crates/ddg-agents-cli/tests/cli_e2e.rs`: mock-SSH 기대 명령 리터럴 동기화(보안 플래그·무업로드·무디렉터리 생성 검증 유지).
- **자동 회귀 재검증:**
  - `cargo test --locked --offline -p ddg-agents-transport`: **62 passed / 0 failed / 1 ignored** (Docker live)
  - `cargo test --locked --offline -p ddg-agents-cli`: **66 passed / 0 failed** (43 unit + 19 `cli_e2e` + 4 `update_cli`)
  - `cargo build --locked --offline -p ddg-agents-cli --bin ddg`: **exit 0**

---

## 4. `V3/S3` 원격 수동 플러그인 수명주기 · 격리 · 철회 검증 (`PASS`)

원격 `~/.config/ddg/plugins/v3_demo` (`plugin.toml`, `protocol_version = 2`, `ext.v3_demo.echo` + `v3_tab` TUI 액션) 대상:

1. **미승인 상태 (`plugin ls -H dotdot-embedding`):** `status: "unapproved"`, 원격 백엔드 PID `0`.
2. **비대화형 승인 거부:** non-TTY `ddg --json plugin trust v3_demo -H dotdot-embedding` → `rc=1`, `approval_required`, PID `0`.
3. **PTY 승인 거절 (`n`):** Target Host(`dotdot-embedding`), pinned `host_id`, 전체 64-hex `Package tree SHA256: da826a7bceaf9cfd9076d3239b0376e743725f4d05dc33109ddcdf05d219c020`, same-UID OS 경고 출력 후 `n` 입력 → `rc=1`, `approval_rejected`, 원격 PID `0`, `staging` 잔여 항목 `0`.
4. **PTY 승인 (`y`) 및 원격 호출:** `rc=0`, `{"ok":true}`, `manual_snapshot` 상태 `running` (`action_rev: 1`), `ddg --json plugin call ext.v3_demo.echo --params '{"text":"remote-ssh-ok"}' -H dotdot-embedding` → `{"echo":"remote-ssh-ok","pid":2463997,"ver":"v1"}`.
5. **PTY 재로드 (`reload`):** `rc=0`, `{"ok":true}`, 재호출 시 신규 PID `2464208` 응답 확인.
6. **원격 `link` 차단:** `ddg --json plugin link /tmp -H dotdot-embedding` → `rc=1`, `host_security_blocked` ("plugin link and unlink are local only").
7. **원격 TUI 비토큰 격리 (`NoSessionBridge`):** `host.plugin_action_run`으로 `v3_tab` 실행(`ses_01m8kawnctsy080e97799h7792`, PID `2466032`, `plugin_origin: action_tui` 영속화). 원격 TUI 자식 프로세스 env 검사 결과 7개 브리지/세션 인증 env(`DDG_SESSION_TOKEN`, `DDG_SESSION_ID`, `DDG_ROOM_ID`, `DDG_HOST_ID`, `DDG_HOST_SOCK`, `DDG_TERMINAL_SOCK`, `DDG_ADMIN_SOCK`) 유출 **0건** 확인.
8. **PTY 철회 (`revoke`) 및 철회 후 재시작 차단:** `ddg plugin revoke v3_demo -H dotdot-embedding` → `rc=0`, 원격 백엔드 즉시 종료. 이후 `ddg --json session restart ses_01m8kawnctsy080e97799h7792 -H dotdot-embedding` → `rc=1`, `{"error":{"code":"plugin_revoked","message":"plugin_revoked"}}`, 원격 TUI 스폰 카운트 추가 증가 **0건**(총 1회 유지). 비토큰 `host.session_restart` 직접 호출도 `token_invalid`로 차단.
9. **정리 및 잔여 상태 확인:** 테스트 탭 종료, `ddg plugin uninstall v3_demo -H dotdot-embedding` (`rc=0`), `~/.config/ddg/plugins/v3_demo` 및 `/tmp/v3_demo_tui_spawns.log` 삭제, 원격 `staging` `0`건, `plugin ls` `[]`, `room ls` `[]`, `machine test dotdot-embedding` 정상(`host_id: e0328c023add97f711d9019b9d1ace84`, `826ms`), 로컬 `/tmp/ddg-linux-amd64` 삭제.

---

## 5. 미검증 / 진행 중 경계

- **`V2/S2` macOS GPUI 실창 검증:** 격리 스택(`/tmp/ddg-v2-s2`) 실행 중, 사용자 수동 5항목 확인 대기 (`IN PROGRESS`).
- **실네트워크 공개 GitHub Release `ddg plugin install <owner>/<repo>@<tag>`:** 합의에 따라 **`NOT RUN`** (로컬 HTTP fixture `UT-07`로만 검증).
- **Windows 실기 (`ConPTY` / DACL) 및 모바일 실기:** **`NOT RUN`**.
- **원격 `git push` / 외부 릴리스 배포:** 미수행.
