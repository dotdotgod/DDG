## Devices and local updates

Local use is offline. Check the local daemon with `ddg machine test local`. For remote use, sign in first (see `ddg skill cloud`).

- `ddg device ls [--org <slug>]` lists Cloud devices. Select a personal device with `-H cloud:<machine-id>` or its unambiguous UUID. Use `-H local` to stay on this computer. If the saved default was retired, select a device explicitly. Retired connection profiles are ignored; DDG leaves the original hosts.json untouched.
- `ddg device enroll [--name <label>] [--org <slug>]` registers this computer after browser approval. Check its identity with `ddg device status [--sync]`. Registration enables remote access by default unless previously disabled.
- `ddg device remove` requests browser revocation for this computer. Complete it in the browser. Enrollment and removal accept `--no-open` to print the approval link instead.

### Local updates

- `ddg --version` prints the installed CLI version without contacting a host. `ddg update status` reads installed and cached state; `ddg update check` explicitly checks GitHub. Both default to `local`, not the configured default machine, and accept `-H <id>` or `-H all`.
- `ddg update apply [--channel <stable|prerelease>] [--version <tag>] [--expected-manifest-sha256 <hex64>] [--allow-downgrade] [--restart-sessions] [--force] [--yes]` and `ddg update rollback [--restart-sessions] [--yes]` only change the local installation. Do not pass `--restart-sessions` without authorization to interrupt active sessions; `--yes` never implies it or `--allow-downgrade`. `--force` only retries a recorded failed version. For local MSI or Debian package installs, use the MSI or apt instead; local apply/rollback reports `managed_by_package_manager`. When supplied, `--expected-manifest-sha256` pins the raw manifest bytes to an independently verified digest and fails before downloading the archive if they differ.
- `ddg update config [--auto-check <on|off>] [--channel <stable|prerelease>] [--repo <owner/repo> | --clear-repo]` reads or changes local update settings and does not accept `-H`. A custom source is flagged but still subject to release integrity and signing checks. Set GitHub credentials through the environment, never `--token`.
- Update commands with `--json` write one JSON object to stdout even on failure; check the exit status and `error.code`. Other commands never check for updates or print update notices.
