## 4. Real-environment user scenario results (`T6-A`)

All scenarios used the common isolation preamble from `SCENARIOS.md`: `HOME`, `DDG_CONFIG_DIR`, `DDG_STATE_DIR`, `DDG_RUN_DIR`, `DDG_PLUGINS_DIR`, `DDG_DIST_DIR`, and `XDG_*`; unset `SSH_AUTH_SOCK`/`DDG_*`; set `DDG_HUB_ENABLED=0`. Afterward, no containers (`0`) or scratch processes (`0`) remained.

### `A1-core` — **PASS**
- Verified `0600` permissions on `agents.json` and `0700` on the configuration directory.
- Verified that all three inputs were blocked (`LD_PRELOAD`, `DDG_HOST_SOCK`, and `OPENAI_API_KEY=sk-secret-999`), with `0` secret values echoed to stderr or stdout.
- Verified that `ddg agent show mock` masks values as `***` by default and displays plaintext with `--reveal-env`.
- In a session launched with `ddg run --bg`, verified `TERM_PROGRAM=ddg`, `0` leaks of parent variables `TMUX`/`KITTY_WINDOW_ID`/`GHOSTTY_RESOURCES_DIR`/`OPENAI_API_KEY`, and injection of profile variables `CUSTOM` and `LD_LIBRARY_PATH`. Observed `agent_state=working` while running and immediate removal from the list on process exit.
- Verified immediate rejection (`invalid_params`) of the non-TTY input `ddg run --json < /dev/null`.
- Verified that `agents.json` remained valid JSON after two processes ran `ddg agent set` concurrently.

### `A2` — **PASS**
- Received one OSC 7501 `?` reply and confirmed `catalog.json` `(mtime, sha256)` was 100% unchanged across ten state transitions ending in `Blocked(permission)`.
- After `SIGKILL` to `ddg-terminal-server core`, confirmed the child PTY survived (`kill -0`). On `core` restart, replay of the Holder `tail` restored `Blocked(permission)`, with zero bytes of duplicate `7501;?` responses to the PTY (total count remained 1).
- After `SIGTERM` shut down `core`, verified removal of `core.pid` and survival of the PTY.
- With a corrupt `agents.json`, verified that `ddg agent ls` failed and `agents.json.corrupt.<ts>` was retained with mode `0600`.

### `A1-live-agents` — **Observations complete (partly `Unverified`)**
| Agent | Version | Observed result | Notes |
|---|---|---|---|
| `pi` | `1.6.1` | **PASS** — After the FIFO `7501;?` reply, observed real OSC 7501 output reporting `agent_state="blocked"`, `blocked_kind="permission"`, `unseen=true`, and `foreground={comm:"node"}` | Initial probe in an isolated `HOME`; paid live LLM turns are `Unverified` |
| `codex` | `0.166.0` | **PASS** — In the initial idle state, observed no OSC 7501 output (`agent_state=null`), and observed the OS fallback `foreground={comm:"codex"}` and `agent_profile="codex"` | Paid live LLM turns and turns with `features.psp` enabled are `Unverified` |
| `claude` | Not installed | **`Unverified`** | No `claude` binary installed on the local machine |

### `A3` (Docker multi-host and safe legacy remote host upgrade) — **PASS**
- Verified against a legacy container bound to loopback (`127.0.0.1:<ephemeral>:2222`): `ddg-agents-host:test`, `features: ["credit_v1","single_control_v1","passthrough_v1"]`, and no PID files.
- An upgrade with incorrect `expected_host_id: "wrong-host-id"` failed closed with `host_id_mismatch`. Confirmed the `hosts.json` SHA-256 and remote `host` daemon PID did not change.
- After pinning the actual `host_id`, ran `ddg machine install` with newly built Linux `arm64` binaries (`DDG_DIST_DIR/linux-aarch64/`):
  - Before: `pty=61, holder=16, host=29, core=14`. After: **`pty=61(alive), holder=16` (unchanged), `host=219` and `core=220` (replaced)**. The PTY stayed up throughout.
  - Verified the `expected_host_id` pin was retained and `hello.features` included `"agent_activity_v1"`.
- Ran `ddg -H remote-a3 run rmock --bg` remotely with `host_overrides.env: {"DROP_ME": null, "REMOTE": "y"}`. Verified remote `env` included `KEEP=1` and `REMOTE=y` but no `DROP_ME`, `pwd=/workspace` (no leak of local `/Users/...`), and normal cleanup of the hidden session after exit.

---
