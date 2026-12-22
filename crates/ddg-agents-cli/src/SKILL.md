---
name: ddg
description: Use DDG for local and Cloud device setup, rooms, terminal sessions, agent orchestration, Native browser control, annotation feedback, Cloud enrollment and scoped Browser Services. 터미널·원격 머신 관리, 에이전트 병렬 작업, 브라우저 제어·주석, 클라우드·포트 연결.
---

# DDG operator manual

Choose a guide for device setup, persistent terminal sessions, agent orchestration, Native browser control, annotation delivery, Cloud enrollment or Browser Services. Use `ddg` for operator commands and `ddg-host` for the authenticated bridge inside a managed PTY.

Use IDs from command results, not display names: `rm_*` is a room, `rm_bg_*` is a host's hidden background room, `ses_*` is a session (tab). Restart preserves the session ID but increments `run_generation`. Interactive attach has a single-controller lease; observer attaches can read without controlling. `ddg session send` is a one-shot PTY write that does not take the lease.

Read just the relevant topic with `ddg skill <topic>` or `ddg --skill <topic>`. `ddg --skill`, `ddg --skills` and `ddg skill` print this index; `ddg skill all` or `ddg --skill all` prints the complete manual.

## Choose a topic / 작업별 안내

- [terminal](references/terminal.md) — Rooms, tabs, send, attach, resume / 방·터미널 세션 관리
- [agent](references/agent.md) — Profiles, runs, hooks / 에이전트 등록·실행·복구
- [orchestration](references/orchestration.md) — Delegate, wait, verify / 병렬 작업 지시·완료 확인
- [browser](references/browser.md) — Native views, Local and Remote control / 브라우저 열기·제어
- [annotation](references/annotation.md) — Element comments and screenshots / 주석 전달·이미지 확인
- [device](references/device.md) — Devices and local updates / 기기·업데이트
- [cloud](references/cloud.md) — Sign in and enroll / 클라우드 로그인·기기 등록
- [worktree](references/worktree.md) — Git checkouts / 워크트리 생성·삭제
- [plugin](references/plugin.md) — Inspect, trust and call / 플러그인 설치·호출
- [troubleshooting](references/troubleshooting.md) — Errors and recovery / 오류 진단·복구

## Start read-only

```sh
ddg --json machine test local
ddg --json session ls -H local --include-hidden
```

Use `ddg --help` for syntax. Verify the host and current generation before writes; pass `--expect-gen` for input. Use `--json` in scripts and inspect errors. Never disclose session tokens or private screen content. Get authorization before interrupting sessions, exposing ports or granting control.

## Offline skill files

Run `ddg skill status` first. Use `ddg skill install` for a missing pack and `ddg skill update` for an outdated one. All three accept `--dir <path>` (default `$HOME/.agents/skills/ddg`) and `--json`. The SHA-256 manifest tracks content: `missing`, `current`, `outdated` or `modified`. For modified or unmanaged legacy files, back up and move the conflicting file aside or install into an empty directory. There is no force override.
