# Security Policy

## Code Signing Policy

DDG releases are not yet signed by SignPath. After SignPath Foundation onboarding, SignPath signing will apply only to official Windows x64 tagged releases built by `.github/workflows/release.yml` on GitHub-hosted runners in the public [dotdotgod/DDG](https://github.com/dotdotgod/DDG) repository:

- `ddg.exe`
- `ddg-host.exe`
- `ddg-terminal-server.exe`
- `ddg-native.exe`
- `ddg-agents-<version>-windows-x86_64.msi`

Free code signing provided by [SignPath.io](https://signpath.io), certificate by [SignPath Foundation](https://signpath.org).

Maintainer [@dotdotgod](https://github.com/dotdotgod) is the committer, reviewer, and release approver. MFA (2FA) is required for GitHub and signing accounts.

Linux checksum files carry independent Ed25519 and GPG signatures. macOS releases use Apple Developer ID signing. Neither uses SignPath.

## Privacy & Telemetry Policy

Local work requires no Cloud sign-in. Sessions, rooms and configuration live on the device running the host. Cloud connections require authentication, device enrollment and an active remote listener. Browser-approved registration enables that listener by default unless explicitly disabled. Browser Services requires approval for specific services of an eligible running parent. Disable remote access on the enrolled device with `ddg cloud access disable`. Install updates locally on each device; do not bypass identity or compatibility checks. Optional GitHub Releases update checks can be disabled with `ddg update config --auto-check off`.

No user files, keystrokes, or personal data are sent to SignPath or the project maintainer.

## Reporting a Vulnerability

[Report vulnerabilities privately through GitHub](https://github.com/dotdotgod/DDG/security/advisories/new). Please coordinate disclosure with the maintainer and do not publish exploits for unpatched vulnerabilities.

## Summary

SignPath signing is not yet in use. After SignPath Foundation onboarding, it will apply only to official Windows x64 tagged releases. The Ed25519 and GPG signatures for Linux checksums and Apple Developer ID signing for macOS are separate. DDG does not collect telemetry or personal data. Optional update checks contact GitHub only. To disable automatic checks, run `ddg update config --auto-check off`. Please [report vulnerabilities privately through GitHub](https://github.com/dotdotgod/DDG/security/advisories/new) and do not publish exploits before a patch is available.
