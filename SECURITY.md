# Security Policy

## Code Signing Policy

DDG Agents releases are not yet signed by SignPath. After SignPath Foundation onboarding, SignPath signing will apply only to official Windows x64 tagged releases built by `.github/workflows/release.yml` on GitHub-hosted runners in the public [dotdotgod/DDG](https://github.com/dotdotgod/DDG) repository:

- `ddg.exe`
- `ddg-agents-host.exe`
- `ddg-terminal-server.exe`
- `ddg-agents-native.exe`
- `ddg-agents-<version>-windows-x86_64.msi`

Free code signing provided by [SignPath.io](https://signpath.io), certificate by [SignPath Foundation](https://signpath.org).

Maintainer [@dotdotgod](https://github.com/dotdotgod) is the committer, reviewer, and release approver. MFA (2FA) is required for GitHub and signing accounts.

Linux checksum files carry independent Ed25519 and GPG signatures. macOS releases use Apple Developer ID signing. Neither uses SignPath.

## Privacy & Telemetry Policy

DDG Agents collects no telemetry, analytics, crash reports, or personal user data. Terminal sessions, rooms, and configuration stay local or on user-configured SSH or Docker hosts. Optional GitHub Releases update checks contact GitHub only. Disable automatic checks with `ddg update config --auto-check off`.

No user files, keystrokes, or personal data are sent to SignPath or the project maintainer.

## Reporting a Vulnerability

[Report vulnerabilities privately through GitHub](https://github.com/dotdotgod/DDG/security/advisories/new). Please coordinate disclosure with the maintainer and do not publish exploits for unpatched vulnerabilities.

## 한국어 요약

현재 SignPath 서명은 적용되지 않았습니다. SignPath Foundation 온보딩 후에는 공식 Windows x64 태그 릴리스에만 적용되며, Linux 체크섬의 Ed25519·GPG 서명과 macOS의 Apple Developer ID 서명은 별개입니다. DDG Agents는 텔레메트리나 개인정보를 수집하지 않습니다. 선택적 업데이트 확인은 GitHub에만 접속하며 `ddg update config --auto-check off`로 자동 확인을 끌 수 있습니다. 취약점은 [GitHub에서 비공개로 신고](https://github.com/dotdotgod/DDG/security/advisories/new)하고, 패치 전에는 익스플로잇을 공개하지 말아 주세요.
