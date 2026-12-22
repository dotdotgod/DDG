# DDG

DDG is a desktop terminal and agent workspace built with GPUI and native `libghostty-vt 1.0.1`. Each device runs `ddg-terminal-server` and `ddg-host` to keep sessions and rooms available across connections. Local work uses a socket and works offline without a Cloud account. Remote connections use DDG Cloud only.

## Connect a Cloud device

1. Install or update DDG **on each device**, including devices you already use. DDG cannot install, update or administer plugins remotely. If versions are incompatible, update on the affected device before reconnecting.
2. On the device you want to reach, run `ddg device enroll` and approve it in the browser. Verify the identity with `ddg device status`. Enrollment does not enable access.
3. Check `ddg cloud access status`. New registrations enable remote access by default unless previously disabled. To turn it back on, run `ddg cloud access enable` there or use **Settings → Devices → Cloud remote access**. Turn it off on that device with `ddg cloud access disable`. To revoke enrollment, run `ddg device remove` and complete browser approval.
4. Sign in on the client, then select the device under **Rooms** or list devices with `ddg device ls` and select `-H cloud:<machine-id>`. Use `-H local` for this computer.

**Migrating:** Back up `~/.config/ddg/hosts.json` before making any manual changes. DDG reads supported local entries without overwriting the legacy file. Retired SSH, container SSH and Docker exec profiles are not converted or dialed. An explicit retired target does not fall back to local. Existing `routes.json` files are ignored and left untouched. Browser Services requires separate approval; there is no general port forwarding.

## Browser

[Browser sources, build instructions and tests](browser/README.md) are included in this checkout.

In any connected room, choose **+ → Browser** to open a standalone browser tab on this device, even when the room is remote. Opening a browser does not discover or forward remote services.

Choose **Browser** (`B`) in the terminal's **New split** menu to open a Local child of the terminal you selected when opening the picker, in either split direction. If that selection or its connection changes, reopen the picker. Local rooms use CEF when available or the bundled browser otherwise. With an eligible foreground local agent pinned to the tab, choose **Annotate**, click an element, type a comment, and **Send** it with a fresh screenshot of the visible page. When unavailable, **Annotate** explains what's missing. When a new local split or **+ → Browser** is pinned at creation to an eligible DDG-launched foreground agent, the toolbar names that agent and shows control as pending. The agent can read and control only the first settled HTTP(S) page. **Stop agent control** works even before that page opens. Navigation, switching, annotation, or a change in the pinned agent revokes access; **Agent control…** explicitly enables it again for the current page. Restored, Remote, CLI, service, and unlinked browsers never gain this permission by default. With an eligible Cloud parent, choose **Services** in the local browser toolbar and explicitly approve the ports to forward.

In a supported, pinned Cloud room, opt in to **Remote** in the browser toolbar to use Chromium on that host. The first switch starts with a blank page. A split stays under the same parent in either mode. You can explicitly give Remote control to the original eligible foreground parent, but splits do not offer disconnect handoff. Switching back returns to the local page; cookies, URLs, and input are not transferred between browsers. Remote input and frames use the existing DDG connection, with no public browser port. On a supported host, **Annotate Remote** in User control lets you select an element, write a comment, and **Send** notes and element metadata to the pinned foreground agent without images.

At 100% zoom the page viewport matches the panel's logical size. Large streamed frames can use fewer image pixels without changing page layout.

The Linux Docker build includes Node.js and Debian Chromium Headless Shell in `ddg-host` by default for x86_64 and arm64, including the Linux release binaries. Nothing downloads when you first open the browser. Run the host as a non-root user on glibc 2.36 or newer with unprivileged user namespaces available for Chromium's sandbox; a restrictive container or OS policy can prevent startup. Keep the sandbox enabled.

Allow about 200 MiB for the host binary, plus roughly 450 MiB of executable space in the DDG state directory for the extracted runtime and its third-party notices. Browser profiles, caches, and staged replacements require additional space. Ordinary Cargo builds without the build-time archive retain the development runtime setup; the bundled Host runtime is Linux-only.

## Shells and executable lookup

Commandless terminals use a login shell on macOS and Linux (including remote hosts and containers) when the target's default shell is supported. Explicit commands are not wrapped in a shell; Windows still uses `COMSPEC`/`cmd.exe` for commandless terminals.

On Unix, a fresh Holder makes one bounded login-shell probe for the `PATH` used by agent preset detection and session commands. Restart the Holder to pick up login-profile changes; reconnecting to it does not refresh that snapshot. `ddg-host` caches its own lookup path for strict reboot Resume. Local Docker discovery, connections, and buildx try inherited `PATH` first, then a cached login `PATH` on a miss (for example, when launched from Finder). None of these lookups change the process-wide `PATH`. Set `DDG_DISABLE_LOGIN_PATH_IMPORT=1` in the relevant process's startup environment to skip the probe without disabling interactive login shells.

## Desktop app requirements

| Platform | Architecture | OS floor | Graphics and runtime |
|---|---|---|---|
| macOS | Apple Silicon and Intel | macOS 11.0+ | Metal-capable GPU |
| Windows | x64 | Windows 10 version 1809 (build 17763) or later | Direct3D 11 (feature level 10_1 or higher), DirectComposition, ConPTY |

These are build and API floors. Physical-hardware testing on macOS 11–12 (Apple Silicon and Intel) and Windows 10 1809 x64 is still pending.

## macOS installation

Choose `ddg-agents-<version>-darwin-arm64.app.zip` for Apple Silicon or `ddg-agents-<version>-darwin-x86_64.app.zip` for Intel Macs. Extract the archive, move `DDG.app` to a writable Applications folder (such as `~/Applications`), and launch it. The current build pipeline targets macOS 11.0 for both architectures, including the source-built Ghostty VT library, and checks the packaged binaries and app metadata. This does not change the requirements of previously published downloads.

## Windows MSI installation

The Windows x64 installer, `ddg-agents-<version>-windows-x86_64.msi`, installs per user. The MSI blocks Windows versions below the OS floor on fresh installs and major upgrades, including silent installs. This check does not apply to repair or uninstall. On Windows 10 version 1809, install KB5005625 or a newer cumulative update and keep trusted root certificates current so Windows can verify Azure Code Signing signatures. Before installing, run `Get-AuthenticodeSignature -LiteralPath '.\ddg-agents-<version>-windows-x86_64.msi'` in PowerShell. Check that `Status` is `Valid`, that the signer certificate matches the independently verified DDG publisher, and that a timestamp certificate is present. Do not establish trust in the publisher from the release file itself.

Run the verified MSI or install it with `msiexec /i <file.msi>`. It installs four executables and a notices file in `%LOCALAPPDATA%\Programs\DDG` without administrator privileges, adds the install directory to the user's `PATH`, and creates a Start menu shortcut. Check the updated `PATH` in a new shell. Before upgrading, repairing, or uninstalling, drain sessions and close the GUI, CLI, host, and terminal server (core and holder). If an executable is locked, the installer fails rather than closing processes automatically or scheduling a reboot. Check the exit code even for unattended installations (`/qn`). To uninstall, use Installed apps in Windows Settings or run `msiexec /x <file.msi>`. Uninstalling removes only what the MSI added and preserves user settings, state, and pre-existing `PATH` entries. Do not use `ddg update apply` or `ddg update rollback` for an MSI installation.

## Linux: Verify the release before running or installing it

Verification requires Python 3.9+ and OpenSSL 3. The installer script requires GNU/Linux with glibc 2.36 or later, the system CA bundle (`/etc/ssl/certs/ca-certificates.crt`), and x86_64 or aarch64. This does not imply support for a Linux desktop app, musl, older glibc versions, or other architectures. This source does not yet include a production installer key. Do not install using the script until the production key and fingerprint are distributed through an independent channel.

1. Verify the dedicated Ed25519 installer public key (SPKI PEM), its key ID, and the SHA-256 fingerprint of the DER-encoded public key through a trusted **independent channel**. Do not establish trust from the release, a script or key it contains, or a fingerprint received alongside them. The installer signing key is separate from the `ddg update` manifest signing key.
2. In a working directory writable only by you, download `SHA256SUMS`, `SHA256SUMS.sig`, and the asset you intend to install from the **same tag** of the official `dotdotgod/DDG` release. Do not use `curl | sh`.
3. Replace the arguments in this example with the actual filename and the values you verified in advance. For a `.deb` installation, specify the `.deb` filename. Run or install only the exact file that passes both signature and checksum verification.

```sh
python3 -I - 'ddg-agents-<version>-install.sh' '/trusted/installer-public.pem' '<key-id>' '<public-key DER SHA-256>' <<'PY'
import base64, hashlib, json, re, subprocess, sys, tempfile
from pathlib import Path

asset, key, key_id, fingerprint = sys.argv[1:]

def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise SystemExit('Duplicate signature envelope field')
    return result

public = subprocess.check_output(['openssl', 'pkey', '-pubin', '-in', key, '-outform', 'DER'])
if (len(public) != 44 or not public.startswith(bytes.fromhex('302a300506032b6570032100'))
        or hashlib.sha256(public).hexdigest() != fingerprint.lower()):
    raise SystemExit('Not the independently verified Ed25519 public key')
with tempfile.TemporaryDirectory() as temp:
    pin, detached = Path(temp) / 'pin.der', Path(temp) / 'signature'
    pin.write_bytes(public)
    envelope = json.loads(Path('SHA256SUMS.sig').read_bytes(), object_pairs_hook=unique)
    if (not isinstance(envelope, dict) or set(envelope) != {'algorithm', 'key_id', 'value'}
            or envelope['algorithm'] != 'ed25519' or envelope['key_id'] != key_id):
        raise SystemExit('Unexpected signature algorithm or key ID')
    raw = base64.b64decode(envelope['value'], validate=True)
    if len(raw) != 64 or base64.b64encode(raw).decode() != envelope['value']:
        raise SystemExit('Invalid Ed25519 signature encoding')
    detached.write_bytes(raw)
    subprocess.run(['openssl', 'pkeyutl', '-verify', '-pubin', '-keyform', 'DER', '-inkey', pin,
                    '-rawin', '-in', 'SHA256SUMS', '-sigfile', detached], check=True)
sums = Path('SHA256SUMS').read_bytes()
if not sums.endswith(b'\n'):
    raise SystemExit('Missing SHA256SUMS record terminator')
entries = {}
for line in sums[:-1].split(b'\n'):
    match = re.fullmatch(rb'([0-9a-f]{64})  ([A-Za-z0-9][A-Za-z0-9._+-]*)', line)
    if not match or match[2] in entries:
        raise SystemExit('Malformed or duplicate SHA256SUMS entry')
    entries[match[2]] = match[1]
with open(asset, 'rb') as f:
    h = hashlib.sha256()
    for block in iter(lambda: f.read(1024 * 1024), b''):
        h.update(block)
if entries.get(asset.encode()) != h.hexdigest().encode():
    raise SystemExit('Missing asset or SHA-256 mismatch')
print(f'Verified: {asset}')
PY
```

If you use `SHA256SUMS.asc`, build a dedicated GPG public keyring using the independently verified fingerprints of the primary key and signing subkey. Confirm that `gpgv --keyring /absolute/path/ddg-installers.gpg SHA256SUMS.asc SHA256SUMS` succeeds and that the signing fingerprint is approved, then check the asset hash as above. Do not trust a general-purpose keyring or an unverified key received with the release. During key rotation, the operator must independently announce the new key ID and fingerprint, the overlap period, and when the old key will be retired. If the key is unknown or retired, stop, verify the new key through an independent channel, and start again by verifying the new version of the script. Do not add keys to an older script yourself.

### Per-user installer script (no sudo)

After verification succeeds, run `sh ./ddg-agents-<version>-install.sh --version <tag>`. By default, the script installs three binaries in `~/.local/bin` and a notices file in `~/.local/share/doc/ddg-agents/`. Use `--prefix /absolute/user/path` to choose another location; this does not automatically configure a separate runtime. If you omit the tag, the script uses the latest published release on the default `stable` channel. `--channel prerelease` includes prereleases. The script prints any required `PATH` command without editing shell startup files.

On subsequent runs, the script passes the authenticated manifest hash to the `ddg` at that prefix and delegates the upgrade to it. It continues to use the existing configuration, state, and runtime directories. It does not overwrite package-manager-owned paths, partial installations, an active runtime from a different prefix, or a CLI that does not support hash binding. Use `--restart-sessions` only if session interruption has been authorized. For an older CLI, do not work around this by upgrading by tag alone without verification. Recover with a complete, independently verified installation or a new, isolated prefix. If the initial installation is interrupted, check the target path, remove only incomplete files created by that attempt, and retry. Do not remove state or lock files. If the binaries were committed and only the notices update failed, rerun the same verified version of the script. A normal CLI rollback does not restore the script's notices file; rerun the verified script for the rolled-back version to bring the file back into sync. To uninstall, drain sessions, stop the processes, and delete only the three binaries and the notices file installed at that prefix.

If `ddg update apply` or `ddg update rollback` reports `legacy_migration_required`, automatic migration is no longer supported for that installation. Preserve the state and any `rollback/prev` backup. On the affected host, manually stop `ddg-host` and `ddg-terminal-server`, replace them with independently verified current release binaries at the reported location, and start them again. A legacy backup is not an automatic rollback candidate.

To keep the notices file in sync with the installed binaries, finish each operation before starting another: do not run the manual installer script, `ddg update apply`, or `ddg update rollback` concurrently for the same installation. The script does not acquire or delete the updater lock itself.

### Debian/Ubuntu package and user service

Install or upgrade the verified `ddg-agents_<version>_<arch>.deb` (`amd64` or `arm64`) with `sudo apt install ./ddg-agents_<version>_<arch>.deb`. The package installs three binaries in `/usr/bin`, documentation, and the `ddg-agents-host.service` user unit, which is **disabled by default**. Package scripts do not start, stop, or restart user hosts or sessions. Update this installation only through `apt`.

- **When first using or switching to the unit:** Drain sessions and shut down the existing on-demand host gracefully. Do not run the existing host and the unit at the same time. Check that the unit and CLI run as the same user and use the same `DDG_*`/XDG configuration, state, and runtime locations (the user service environment can differ from your current shell). Run `systemctl --user daemon-reload`, then enable and start the unit with `systemctl --user enable --now ddg-agents-host.service`. Check `systemctl --user is-active ddg-agents-host.service` and `systemctl --user show -p MainPID ddg-agents-host.service`. Verify that `/proc/<PID>/exe` for that PID points to `/usr/bin/ddg-host`, and that `/usr/bin/ddg --version` and `ddg --json status -H local` show the expected version and local host.
- **When upgrading:** Replacing files on disk does not replace running processes. Drain sessions and confirm that any remaining old core and holder processes have exited before starting the new binaries. Then repeat the status checks above. `systemctl --user restart ddg-agents-host.service` is not a token-preserving handoff. A cold start does not recover existing bridge tokens and may terminate legacy PTYs. `KillMode=process` stops only the host, so any surviving terminal server, core, or holder processes may not restart or upgrade.
- **When uninstalling:** From each account that used the service, drain sessions and run `systemctl --user disable --now ddg-agents-host.service`. Once you have confirmed that no DDG processes remain, have an administrator run `sudo apt purge ddg-agents`, then have users run `systemctl --user daemon-reload`. Uninstalling does not delete user configuration, state, or runtime data.

<details>
<summary>Offline Bookworm test for the installer script</summary>

Set `FIXTURES_DIR` to the absolute path to real Linux T1 binary fixtures. Each of the `0.1.0`, `0.1.1`, and `0.1.1-beta.1` subdirectories must contain `ddg`, `ddg-host`, `ddg-terminal-server`, and `THIRD_PARTY_NOTICES.txt`. The binaries must match the container's native architecture (arm64 or amd64). The original manual lifecycle test ran on arm64; CI runs the offline installer lifecycle on amd64.

Set `BOOKWORM_IMAGE` to a locally available Bookworm image reference, such as `rust:1-bookworm` or the same image pinned by registry digest for reproducibility. The image must contain `sh`, Python 3, OpenSSL 3, `ca-certificates`, and the `dpkg` tools. Use the temporary CA, key, and HTTPS server only within a disposable container with no external network access. Run test installations and upgrades as a non-root user.

```sh
: "${FIXTURES_DIR:?Set the absolute fixture path}" "${BOOKWORM_IMAGE:?Set a locally available Bookworm image reference}"
docker run --rm --network none --pull never \
  --mount "type=bind,src=$PWD,dst=/repo,readonly" \
  --mount "type=bind,src=$FIXTURES_DIR,dst=/fixtures,readonly" \
  -w /repo "$BOOKWORM_IMAGE" \
  sh -c 'sh -n scripts/release/install.sh && sh -n scripts/release/test-install.sh && sh scripts/release/test-install.sh'
```

</details>

## Workspace layout

- `crates/ddg-agents-proto`: 9-byte binary framing, JSON-RPC 2.0, `pty.*`, `host.*`, and `ext.*` contracts, and automatic OpenRPC 1.3 schema generation ([schema/ddg-terminal-server.openrpc.json](schema/ddg-terminal-server.openrpc.json), [schema/ddg-agents-host.openrpc.json](schema/ddg-agents-host.openrpc.json))
- `crates/ddg-agents-vt`: Ghostty VT 1.0.1 C ABI wrapper (`paint()`, `continuation`, `snapshot`, and `Relay` query filtering)
- `crates/ddg-terminal-server`: Minimal single-host terminal server (three-tier architecture with Holder and Core, credit-based flow control, and a single controller)
- `crates/ddg-agents-host`: Standard entry point for a single host (room and tab catalog in `catalog.json`, spaces and launcher, zero-parse stream passthrough, and a backend plugin host for `ext.<name>.*`)
- `crates/ddg-agents-transport`: Client-side crate for connecting to multiple hosts over four transports
- `native/`: Official GPUI client (`ddg-native`)
- `docker/`: Non-root Docker runtime with a bundled Linux Host Browser (`Dockerfile`, `entrypoint.sh`, `docker-compose.yml`, `examples/Dockerfile.pi`)

## Documentation

- [Installation, development, testing, and Docker](native/README.md)
- [Project handoff](docs/HANDOFF.md)
- [Product requirements](docs/spec/REQUIREMENTS.md)
- [Host session design and implementation records](docs/plan/host-sessions/README.md)

Write project documentation and release drafts in English. Review generated release notes for English before publication.

When a document exceeds the Markdown length limit, keep the original file as an index and move each major section into a directory named after the document in lowercase kebab-case. For example, `TASKS.md` links to `tasks/VERIFICATION.md` for its Verification section. Keep subsections, tables, and code examples together, preserve heading order, and check relative links after moving content.

## License and code signing policy

DDG is distributed under the Apache-2.0 [license](LICENSE). See [SECURITY.md](SECURITY.md) for the code signing, privacy, and vulnerability reporting policies.

SignPath signing is not yet in use. The notice below applies only to official tagged Windows x64 releases after SignPath Foundation onboarding.

Free code signing provided by [SignPath.io](https://signpath.io), certificate by [SignPath Foundation](https://signpath.org).
