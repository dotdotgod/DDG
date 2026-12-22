---
name: ddg-host
description: Use the authenticated in-session bridge to manage DDG terminal sessions and Git worktrees and write PTY input.
---

# DDG in-session bridge

Run `ddg-host` inside a managed PTY. For external operator workflows and machine setup, run `ddg --skill` instead. `ddg-host --skill` (alias `--skills`) prints this manual without a running host or session credentials.

The PTY gets `DDG_SESSION_ID`, `DDG_ROOM_ID`, `DDG_HOST_ID`, `DDG_HOST_SOCK`, `DDG_TERMINAL_SOCK`, and `DDG_SESSION_TOKEN`. The bridge reads its socket and token from the environment. Never pass `--token`, log the token, or forward it to another agent. Use the current `run_generation` from session results, not an assumed `DDG_RUN_GENERATION` variable (not injected). Session IDs (`ses_*`) survive restarts; the generation changes and the token rotates.

## Host and session commands

The following are arguments to `ddg-host`. Responses are JSON by default; do not pass `--json`.

- `host list`: list this host and known peers.
- `session create [--host <id>] [--room <room_id>] [--cwd <dir>] [--name <name>] [-- <cmd...>]`: start a session (default shell if no command). Without `--room`, it starts hidden in the host's `rm_bg_*` room. Regular rooms use `rm_*` IDs.
- `session list [--host <id|all>] [--room <room_id>] [--include-hidden]`: discover session IDs and generations. Check the `errors` array for partial failures when querying all hosts; `all` is only valid here.
- `session move <session_id> [--host <id>] (--room <room_id> | --new-room [name])`: promote a hidden session without restarting it.
- `session restart <session_id> [--host <id>]`: start a new run, terminating the current run if it is active. `session close <session_id> [--host <id>]`: terminate the session, not just detach. Never close or restart another user's sessions without authorization.
- `session screen <session_id> [--host <id>] [--lines <n>] [--max-bytes <n>]`: read terminal text. `session write <session_id> [--host <id>] [text | --stdin] [--enter] [--expect-gen <n>]`: send PTY input without taking the interactive control lease. Read the generation and pass `--expect-gen` when a restart could race the write. `--enter` appends a carriage return.

### Link an agent conversation to this run

- `ddg-host session bind-agent --provider <pi|antigravity|claude-code|codex|opencode> --conversation-id <id> --cwd <canonical-absolute-dir> --launch-mode <direct|interactive_shell> --invocation-nonce <nonce> [--store-scope <scope>]`
  OpenCode v2 links the active interactive TUI session. Recovery uses `opencode --session <id>`; if the saved ID is missing, OpenCode can create it on the first prompt.
- `ddg-host session unbind-agent [--invocation-nonce <nonce>]`: clear this run’s binding. A mismatched nonce leaves a newer binding intact.

Use the injected session token and socket. Neither command accepts a target, host, token argument or launch command. Use a fresh nonce per agent invocation; don't log private IDs, paths, or tokens. A successful bind only records the conversation: without a verified adapter the host reports `manual_picker_only` and launches nothing.

### Naming a new tab

Use `--name` to set the fixed tab name (`tab.name`) and initial live terminal title. For example, `ddg-host session create --name rules-sol -- pi` starts a named hidden session. The process can change the live title without affecting the fixed tab name. This does not rename an existing tab.

The connected host must advertise `tab_create_name_v1`; an explicit `--name` (even with an empty value) fails before any create request is sent if the feature is missing. Omit `--host` or use `--host local` or the current host ID for a named create. Cross-host relay rejects named creates before forwarding, even if the local host advertises the feature. Omitting `--name` preserves compatibility with older hosts and existing relay behavior.

For operator scripts, migrate the old room-naming command `ddg run pi --new-room --name lab` to `ddg run pi --new-room --room-name lab` after installing the new CLI. `ddg room create --name` still names the room, and `session move --new-room [name]` still takes an optional destination room name.

**Rollout:** Update Native before or alongside the host. Older Native clients can expose aliases from the new host in OS notifications, including on the lock screen. Updated Native keeps aliases out of OS notifications; in-app toasts are unchanged.

## Git worktrees (same host only)

Use the bridge's injected credentials. These commands require a visible standard room on the current host; do not use `--host` to relay them or retry failures through the operator CLI. Use absolute paths on this host and the repository ID returned by `worktree ls`, not a branch or folder name.

A visible room automatically follows the Git repository of its first tab, including after host startup. Use `worktree ls` to discover its `repo_id`.
- `worktree ls --room <room_id>`: list the room's registered linked worktrees, including those created outside DDG. The primary worktree is excluded. The result is `{}` when no repository is detected; otherwise, read `repo.repo_id` and `repo.status.kind`. A repository with no linked worktrees returns `status.kind: ok` and `items: []`; an inventory error is not an empty inventory.
- `worktree add --room <room_id> --repo <repo_id> <path> (--branch <existing> | --new-branch <name> [--start-point <ref>] | --detach <ref>)`: create a linked worktree. The nested `repo_worktrees` lists only linked worktrees.
- `session create --room <room_id> --repo <repo_id> --worktree <registered_path> [--cwd <dir>] [-- <cmd...>]`: start a session scoped to a linked worktree. The worktree path is the default working directory. The primary worktree cannot be scoped, but an unscoped Room General session can use it as `--cwd`.
- `worktree rm --room <room_id> --repo <repo_id> <registered_path> [--force-level <0|1|2>]`: remove a linked worktree with Git, without deleting the branch or stopping sessions. The primary worktree cannot be removed, even with force. The nested `repo_worktrees` lists only linked worktrees. Inspect the target and obtain authorization before removal. Use an explicit force level only when authorized; level 1 passes one `-f`, level 2 passes two. Use `worktree ls` to reconcile if `git_removed` is true but `catalog_saved` is false. Do not repeat the removal.

## Write input and collect results

`ddg-host session write` authenticates as the current session run using its injected bridge credentials. `ddg session send` is a separate operator write over the selected machine connection, even inside a managed PTY. A successful write is not proof that the target read or executed the input. Use `--enter` only when you intend to submit.

Omitting `--host` targets the current host. Cross-host commands require a serving host configured with `DDG_HUB_ENABLED=1` and a pinned peer profile; check `host list` first.

For task reporting, give the worker a unique marker per turn in two pieces; keep the joined marker out of the prompt. The worker ends its own session report with the joined marker on its own line. The lead uses `ddg --json session wait <session_id> --output <marker> --timeout 180` and then `ddg --json session read <session_id> --lines 80` on the same host. Verify the report, generation, turn, and actual work; a marker match is only a signal to inspect. See `ddg --skill` for the operator workflow.

Check exit status and stderr. Bridge errors are prefixed with `ddg-host:`, followed by details (JSON for RPC errors). If credentials are missing or stale, run from the live session; do not supply a token on the command line. On a generation mismatch or a stopped target, read the session list again before attempting another write. Do not bypass permission or control errors.
