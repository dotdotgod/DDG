---
name: ddg
description: Manage local and remote DDG machines, rooms, persistent terminal sessions, and inter-session messaging via the ddg operator CLI and in-session ddg-agents-host bridge CLI.
---

# DDG operator manual

Use `ddg` from any shell to manage machine profiles, rooms, and persistent terminal sessions. Inside a managed PTY, `ddg msg` can use the authenticated bridge through the injected `$DDG_SESSION_TOKEN` and `$DDG_HOST_SOCK`. Use `ddg-agents-host` for the full bridge API.

Use IDs from command results, not display names: `rm_*` is a room, `rm_bg_*` is a host's hidden background room, `ses_*` is a session (tab), and `msg_*` is an inbox message. Restart preserves the session ID but increments `run_generation`. Interactive attach has a single-controller lease; observer attaches can read without controlling. `ddg session send` is a one-shot PTY write that does not take the lease.

## Machines and remote setup

- `ddg machine ls [--probe]` lists local profiles; `--probe` adds live health and identity results. `ddg machine discover` lists SSH config and Docker candidates without adding them.
- `ddg machine add <target-or-quoted-ssh-cmd> [--install | --no-test]` normally tests the connection and pins the returned `expected_host_id` before saving. Example: `ddg machine add 'ssh -p 2222 user@host' --id worker --install`. For Docker use `ddg machine add --docker <container> [--ssh-host <host>]`; for a container with SSH use `ddg machine add --container-ssh <user@host:port>`.
- `--install` uploads platform-matched binaries over SSH (including container SSH), verifies the handshake, and pins identity. It is not supported over Docker exec or local transport. `--no-test` saves without probing or pinning and skips installation even if both flags are given. For an existing SSH profile, use `ddg machine install <id>`.
- `ddg machine test <id>` probes without changing the profile. `ddg machine default <id>` changes the default selection. `ddg machine rm <id>` removes the profile, not the remote software or sessions; `local` and the last machine cannot be removed.
- SSH uses `StrictHostKeyChecking=yes` in batch mode. Set up trusted known-host entries and keys first (`--known-hosts` and `--identity` can select files). The SSH host key and DDG's pinned `expected_host_id` are separate checks. Investigate mismatches; never bypass them.

## Updates

- `ddg --version` prints the installed CLI version without contacting a host. `ddg update status` reads installed and cached state; `ddg update check` explicitly checks GitHub. Both default to `local`, not the configured default machine, and accept `-H <id>` or `-H all`.
- `ddg update apply [--channel <stable|prerelease>] [--version <tag>] [--expected-manifest-sha256 <hex64>] [--allow-downgrade] [--restart-sessions] [--force] [--yes]` and `ddg update rollback [--restart-sessions] [--yes]` target one machine (local or pinned SSH). For Docker or container SSH, update the image and recreate the container instead. Do not pass `--restart-sessions` without authorization to interrupt active sessions; `--yes` never implies it or `--allow-downgrade`. `--force` only retries a recorded failed version. For local MSI or Debian package installs, use the MSI or apt instead; local apply/rollback reports `managed_by_package_manager`. When supplied, `--expected-manifest-sha256` pins the raw manifest bytes to an independently verified digest and fails before downloading the archive if they differ.
- `ddg update config [--auto-check <on|off>] [--channel <stable|prerelease>] [--repo <owner/repo> | --clear-repo]` reads or changes local update settings and does not accept `-H`. A custom source is flagged but still subject to release integrity and signing checks. Set GitHub credentials through the environment, never `--token`.
- Update commands with `--json` write one JSON object to stdout even on failure; check the exit status and `error.code`. Other commands never check for updates or print update notices.

## Tab naming migration

Starting with the release that introduces `tab_create_name_v1`, `ddg run --name` sets the new tab's display alias (`tab.name`) in any placement. `--room-name` names the room and requires `--new-room`.

- Before: `ddg run pi --new-room --name lab` named the room `lab`. In the new release that same command names the tab `lab`, not the room. Migrate scripts to `ddg run pi --new-room --room-name lab` once the new CLI is installed.
- Name both: `ddg run pi --new-room --room-name lab --name first-tab`. Name a background tab: `ddg run pi --bg --name worker-a`. Name a session directly: `ddg session create --background --name rules-sol -- pi`.
- `--title` still sets the initial live terminal title, which the process can change; it can be used alongside `--name` and does not set or overwrite the alias. The alias is saved when the tab is created. With `run --new-room` and a name or title, promotion into the new room is a separate step. If promotion fails, use the session ID in the error to check what was created before retrying.
- Unchanged: `ddg room create --name lab` names only the room; `ddg session move <session_id> --new-room [name]` optionally names the destination room; `ddg session split` does not accept `--name`.

An operator connection or an authenticated session on the same host can name a new visible or hidden tab. The receiving host must advertise `tab_create_name_v1`; otherwise an explicit `--name` (even an empty value) fails before any create request is sent. Omitting `--name` preserves compatibility with older hosts. If a same-host token returns `TOKEN_INVALID`, a named create fails without falling back to operator creation; unnamed creates keep the existing fallback. `TOKEN_REVOKED` fails either way. Naming is display-only and does not grant rename rights: renaming an existing tab remains operator-only in a visible room.

**Rollout:** Update Native before or alongside the host. Older Native clients connected to the new host can expose tab aliases in OS notifications, including on the lock screen. Updated Native keeps aliases out of OS notifications (`Agent` is the fallback when there is no profile or known app label); in-app toasts are unchanged.

## Agent profiles and runs

- `ddg agent ls` lists profiles and the default. `ddg agent add <id> [--label <label>] [--icon <icon>] [--cwd <dir>] [--default] -- <argv...>` creates a profile from literal argv, without shell evaluation. `ddg agent set <id>` accepts the same options; omit `-- <argv...>` to keep the existing command.
- `ddg agent presets [-H <id>] [--no-detect] [--json]` lists built-in presets and whether each is registered locally. Detection checks the selected machine. `--no-detect` is offline; an older host without detection support also reports `unknown`, not `not_found`.
- `ddg agent add --preset <id>` registers a built-in preset without contacting a host. You can override `--label`, `--icon`, `--cwd` and `--env KEY=VALUE`. Only explicit `--default` makes it the default. An existing ID is never overwritten.
- `ddg agent add --detected [-H <id>] [--json]` adds only missing presets found on that machine, in one save. It reports already registered IDs and unknown results separately, never changes the default, and leaves `agents.json` untouched if there is nothing to add. Unsupported or inconclusive detection fails with `presets_unavailable`. The command does not take profile overrides.
- `ddg agent show <id>` masks environment values in text and JSON. Use `--reveal-env` only when you intend to disclose them. Use repeatable `--env KEY=VALUE` and `--unset-env KEY` to edit environment entries. Reserved and secret environment keys cannot be stored.
- `ddg agent set <id> --host-override <machine>` applies `--cwd`, `--env`, `--unset-env`, and `-- <argv...>` to that machine's override. An override `--unset-env` suppresses inherited keys (`null` in JSON). Use `ddg agent rm <id> --host-override <machine>` or `ddg agent set <id> --clear-host-override <machine>` to remove an override. `ddg agent rm <id>` deletes the profile. `ddg agent default <id>` selects the default; `ddg agent default --clear` clears it.
- `ddg run [agent] [--room <room_id> | --new-room [--room-name <room>] | --bg | --background] [--cwd <dir>] [--name <alias>] [--title <title>] [--cols <n>] [--rows <n>] [-- <extra-args...>]` launches a profile. With no agent ID, it uses the configured default. It attaches in a TTY unless you use `--bg`, which returns a hidden session ID without attaching and is required in scripts or with `--json`. Without a placement option, a visible session on the selected host gets a sibling tab; otherwise, a new visible room is created. Press `Ctrl-]` to detach without stopping the session.
- Inside a managed PTY, `ddg run` and `ddg session create` automatically record the calling session as parent when targeting the same host, using the injected session token.
- `ddg room create`, `ddg session create`, and `ddg session split` accept `--agent <id>`. With `--agent`, arguments after `--` append to the profile's command. Without it, those commands keep their existing default-shell and literal-command behavior. Profile runs use the explicit CWD first, then the machine override, then the profile CWD. Only local launches can fall back to your current directory.
- Agent profiles live in `agents.json` next to the selected `hosts.json` (pass `--config <hosts_path>` to change the location). They do not inherit the caller's environment.

## Repositories and worktrees

- `ddg repo attach <room_id> <path> [--label <name>]` registers a Git repository in a visible room; the result gives its `repo_id` (`repo.id` in JSON). `ddg repo detach <room_id> <repo_id>` unregisters it without deleting Git worktrees; affected tabs move to the room's general scope.
- `ddg worktree ls <room_id> [--repo <repo_id>]` lists worktrees from Git, including ones created outside DDG. With `--json`, check each repository's `status.kind`: an inventory error is not an empty inventory.
- `ddg worktree add <room_id> <repo_id> <path> (--branch <name> | --new-branch <name> [--from <ref>] | --detach <ref>)` creates a worktree on the selected host.
- `ddg worktree rm <room_id> <repo_id> <worktree_path> [--force | --force-locked]` deletes a worktree using Git. The default refuses dirty or locked trees; `--force` permits dirty removal, and `--force-locked` passes Git's double force to also override locks. Never retry automatically. If `git_removed: true` but `catalog_saved: false`, Git deletion succeeded; use `worktree ls` to reconcile the catalog, not another removal.
- `ddg session create --room <room_id> --repo <repo_id> --worktree <path> [--cwd <dir>] [-- <cmd...>]` places the tab in a registered worktree. Provide both scope flags and a visible room (not `--background`). Without explicit `--cwd`, the worktree is the starting directory, even for an agent profile. `ddg run` does not take scope flags.
- These commands accept `--json` and `-H <host>`, not `-H all`. Paths are on the selected host; use absolute paths. The host must advertise `git_worktrees_v1` (otherwise `host_update_required`).

## Rooms and sessions

- `ddg ls` or `ddg status` shows all machines by default. Select a machine profile with `-H <id>`. `ddg room ls` and `ddg session ls` default to the configured machine; both take `--include-hidden` and `-H all`. On all-host queries, a successful exit can still contain failures in the JSON `errors` array alongside reachable hosts' data. With one selected host, a connection failure is a command error. Do not use `-H all` for writes.
- `ddg room create [--name <name>] [--icon <file>] [--cwd <dir>] [-- <cmd...>]` starts a room with its first session. Without a command, creation starts a default shell. `ddg room edit <room_id> [--name <name>] [--icon <file> | --clear-icon]` changes only the supplied fields. The CLI reads PNG, JPEG, WebP, SVG, or ICO files locally, including when targeting a remote host. Icon operations require host support. If the icon upload fails after creation, use the reported room ID to retry with `room edit`. `ddg room rename <room_id> (<name> | --clear)` sets or clears the custom name. `ddg room close <room_id> [--yes]` closes the room's sessions; `--yes` is required for multiple tabs. Background rooms cannot be closed this way.
- `ddg session ls [--room <room_id>] [--include-hidden]` returns session IDs, runtime state, generation, and negotiated agent activity, including foreground hints when available. `ddg session create [--room <room_id> | --background] [--cwd <dir>] [--name <alias>] [--title <title>] [-- <cmd...>]` creates a session; omitting `--room` also selects the hidden background room. Creation supports `--cols` and `--rows`.
- `ddg session read <session_id> [--lines <n>] [--max-bytes <n>]` reads the terminal screen. `ddg session send <session_id> [text | --stdin] [--enter] [--expect-gen <n>]` writes bytes, not an inbox message. Quote text as one argument or pipe bytes with `--stdin`. `--enter` appends a carriage return.
- `ddg session split <session_id> [--horizontal | --vertical] [--ratio <15..85>] [--cwd <dir>] [--title <title>] [--cols <n>] [--rows <n>] [-- <cmd...>]` starts a new pane beside a visible session (horizontal, 50% by default), inheriting the anchor's working directory unless overridden. Plain output is the new session ID and room ID, separated by a tab.
- `ddg session move <session_id> (--room <room_id> | --new-room [name])` promotes a hidden session into a visible room without restarting it. `ddg session restart <session_id> [--cols <n>] [--rows <n>]` starts a new run, terminating the current run if it is active. `ddg session close <session_id>` terminates the session.
- `ddg session wait <session_id> [--output <pattern>] [--timeout <secs>] [--or-message]` waits for exit/close, or for literal screen or terminal output (ANSI escapes are ignored). The timeout defaults to 180 seconds. JSON reports `reason`: `exited`, `closed`, `output`, `message`, or `timeout`. A timeout is a successful check-in, not a match; check `reason` or `matched`. With `--output`, an exit before a match fails with `session_exited`. Inside a DDG session, `--or-message` can return one message from your own inbox instead. A message racing another wait result may already have been delivered to the waiter.
- `ddg session attach <session_id> [--readonly] [--force] [--history <n>]` streams a session. It accepts input from a TTY when you have control; `--readonly` observes, and `--force` may take control from another client. Press `Ctrl-]` to detach without terminating. With `--json`, output is newline-delimited JSON with `session_id` and base64 `data_b64`.

Operator attach, wait, restart, and close work on hidden background sessions directly; no promotion is needed. Background sessions are removed on exit, so start waiting before they finish.

Example: after creating a session and reading its current generation, substitute its ID and generation below.

```sh
ddg --json session ls -H local --include-hidden
ddg --json session send ses_example hello --enter --expect-gen 1 -H local
ddg --json session read ses_example -H local
```

## Inbox messages (not terminal input)

- `ddg msg send <session_id> <text>` or `ddg msg send --to <session_id> --stdin` sends up to 65,536 bytes. Inside a session, with no `-H` or `--config`, the message uses the bridge and your `ses_*` sender identity. Outside a session, or with an explicit `-H <profile>` or `--config`, it uses the selected machine profile and `host.tab_msg_send` with sender `operator`. The operator route does not need hub relay. For authenticated cross-host sending as a session, use `ddg-agents-host msg send --host <id>` with a configured hub.
- `ddg msg recv [--max <n>] [--wait-ms <ms>]` drains your own inbox (default: 256 messages, zero wait). Use `--wait-ms` instead of polling. With `--json`, it prints an array of messages.
- `ddg msg subscribe` streams one message per line (JSON records with `--json`); stop with Ctrl-C. Recv and subscribe require a live in-session environment and do not accept `-H` or `--config`. JSON message payloads use base64 `data_b64`. `inbox` is an alias for `msg`.

## Backend plugins (operator)

- `ddg plugin ls [-H <id>|all]` lists provenance, status, capabilities and advertised methods. `ddg plugin inspect <name> [-H <id>]` shows one plugin. These read the configured default machine unless you select one. All-host JSON includes per-host `errors` alongside successful `hosts`.
- `ddg --json plugin call ext.<name>.<method> [--params '<json>' | --stdin] [-H <id>]` invokes an advertised method on the selected host over the **operator RPC** connection. Omit both input flags for `{}`. Noninteractive scripts may call approved, active plugins; inspect errors on stderr and do not automatically retry a call with an unknown outcome.
- `ddg plugin install <owner/repo[@tag]> [-H <id>]` takes a prebuilt public GitHub Release (latest if the tag is omitted), without GitHub credentials. The release must attach exactly one `ddg-plugin-release.json` with `schema_version: 1`, `plugin_name`, `version` and `assets` entries with `name`, `platform`, `size` (bytes) and `asset_sha256`. Use an exact platform (for example `linux-aarch64` or `darwin-arm64`) or `any`; the selected package must be a .zip or .tar.gz with the plugin manifest at its root. The CLI verifies and extracts locally, then inspects the running daemon without starting it. No package upload or target staging happens until approval. If the result is `commit_uncertain`, do not re-install automatically: run `ddg plugin ls -H <id>` and check the tree digest.
- `ddg plugin link <dir>` approves mutable development code; `ddg plugin unlink <name>` removes the link without deleting its source. Both are local only. `ddg plugin trust <name> [-H <id>]` reviews and approves a frozen manual snapshot. Install/link/trust show full digests, source/capability changes, command, subscriptions and actions; replacing a different source requires retyping the exact name. Plugin code runs as the host's OS user, not in an OS sandbox, and a digest does not authenticate the publisher.
- `ddg plugin reload|revoke|uninstall <name> [-H <id>]` reloads, revokes trust, or removes the managed install without restarting the host. Edited linked code can run at reload; changes to command, capabilities, subscriptions or actions require approval again. Management defaults to local; remote operations require one explicit pinned SSH profile, the fixed `ddg-agents-host plugin-admin` helper on the SSH command PATH, and an already running daemon. Neither `-H all` nor in-place container management is supported. All management requires **TTYs on stdin and stderr**, even with `--json`; there is no automatic approval flag.
- Plugin code uses the separate **stdio reverse JSON-RPC API**, not `ddg plugin call`, operator/terminal/admin sockets or session tokens. Only approved capability-scoped reverse methods are available. The unchanged `crates/ddg-agents-host/examples/demo_plugin.py` is a methods-only v1 example. The opt-in v2 package in `crates/ddg-agents-host/examples/visible_demo/` demonstrates `plugin.event` and `host.visible_state_get`: wait for the initial resync notification, then use the snapshot watermark and refresh on overflow or out-of-order delivery.

## Bridge inside a session

Run `ddg-agents-host --skill` for the bridge manual. The PTY gets `DDG_SESSION_ID`, `DDG_ROOM_ID`, `DDG_HOST_ID`, `DDG_HOST_SOCK`, `DDG_TERMINAL_SOCK`, and `DDG_SESSION_TOKEN`. Do not rely on `DDG_RUN_GENERATION`; this version does not inject it. Read `run_generation` from session results instead.

- `ddg-agents-host host list` shows the local host and known peers.
- `ddg-agents-host session create` defaults to hidden; add `--room <room_id>` to target a room. In the release introducing `tab_create_name_v1`, `--name <alias>` is available for local creation only: cross-host session relay rejects named creates before forwarding. Unnamed relay is unchanged. Connecting directly as an operator with `ddg -H <id>` is not session relay. `ddg-agents-host session list` supports `--room`, `--include-hidden`, and `--host all`. Use `ddg-agents-host session move` with `--room` or `--new-room [name]` to promote; use `ddg-agents-host session close` or `ddg-agents-host session restart` when authorized. Each takes a session ID.
- `ddg-agents-host session screen <session_id> [--lines <n>] [--max-bytes <n>]` reads the screen. `ddg-agents-host session write <session_id> [text | --stdin] [--enter] [--expect-gen <n>]` writes PTY input without taking control.
- `ddg-agents-host msg send <session_id> <text>` sends an inbox message (also accepts `--to <session_id>` and `--stdin` instead of positional ID and text). `ddg-agents-host msg recv [--max <n>] [--wait-ms <n>]` returns a JSON array, empty on timeout. Use `--wait-ms` instead of sleeping or polling. `ddg-agents-host msg subscribe` streams one JSON message per line. Payloads use base64 `data_b64`.
- Without a target the bridge uses its own host. With `DDG_HUB_ENABLED=1` on a serving host and pinned peer profiles, session commands and `msg send` accept `--host <id>` for cross-host relay; recv and subscribe are for the caller's inbox. The bridge already outputs JSON; do not add `--json` to bridge calls.

## Guardrails and errors

- Never pass `--token` or print/copy the injected token. Always use `--json` when scripting `ddg`. Check exit status and any partial results. For race-sensitive terminal input, get the current generation first and pass `--expect-gen`; after a mismatch, recheck the target before retrying.
- Don't close or restart user sessions without authorization. Don't remove `local` or `rm_bg_*`; clean up only scratch sessions you own unless asked to affect other sessions. For scratch testing, set `DDG_STATE_DIR`, `DDG_RUN_DIR`, and `DDG_CONFIG_DIR` to fresh private directories for the test host and CLI.
- Outside `ddg update`, a failed `ddg --json` command reports `{"error":{"code":"...","message":"..."}}` on stderr. For `not_installed`, use the SSH install workflow. For `host_key_mismatch` or `host_id_mismatch`, stop and verify identity. For `auth_required`, fix SSH credentials. For `generation_mismatch` or `session_not_running`, refresh session state. For `control_denied` or `permission_denied`, do not force or bypass control without authorization. Bridge errors appear on stderr with the `ddg-agents-host:` prefix; RPC errors include JSON details after that prefix.

Use `ddg --help` for the full flag list. `ddg --skill` (alias `ddg --skills` or `ddg skill`) prints this file. `ddg skill install [--dir <path>]` replaces `SKILL.md` in the specified directory or in `$HOME/.agents/skills/ddg` by default.
