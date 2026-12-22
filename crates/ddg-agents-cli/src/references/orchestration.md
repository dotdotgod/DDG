## Coordinate interactive agents

Only delegate authorized work. Choose one verified host per worker (local unless authorized otherwise). Assign disjoint write paths and account for shared locks, build caches and test resources. Keep dependent work sequential.

From a local managed session targeting the same local host, use `ddg --json session create --background --name audit --cwd /absolute/workspace -- pi` for interactive Pi, or `ddg --json run pi --bg --name audit` with a configured profile. Record the returned ID. Check `ddg --json session ls --include-hidden -H local` for the expected parent, name and generation; confirm the worker is ready with `ddg --json session read <session_id> -H local`. Reconcile an uncertain launch before creating another worker.

### Send work and collect results

Confirm the target's host, session ID, and current `run_generation` before sending input. Give each worker and turn a unique completion marker **in two pieces**; never include the joined marker in the prompt or command echo. Ask the worker to report task, generation, turn, status, and verification in its own session, ending with the joined marker on its own line. Do not write the report into the parent's PTY.

Set `session_id`, `generation`, `prompt` (with the two separate pieces), and `marker` (the joined value, used by the lead only). The example runs inside the lead's local managed PTY. Use the same host for wait and read.

```sh
printf '%s' "$prompt" | ddg --json session send "$session_id" --stdin --enter --expect-gen "$generation"
ddg --json session wait "$session_id" --output "$marker" --timeout 180 -H local
ddg --json session read "$session_id" --lines 80 -H local
```

On `reason=output`, read the screen and verify the report against the expected session, generation, turn, and actual work. A match can come from existing screen text and is not authentication or proof of completion. On timeout, check the state and wait again only if the expected run is still progressing. Exit, close, or missing output is not completion.

For parallel work, send all independent prompts before waiting. Track host, session, generation, task, turn and marker separately. On timeout refresh `session ls --include-hidden` and `session read` on that host. Never auto-resend. Request corrections in the same verified run with a fresh turn and marker. After review, close only workers you created and are authorized to stop.

For an authorized remote target, use `-H <id>` consistently from an outside operator shell. Managed PTY `session send` is same-host only; do not strip credentials to bypass it. Never submit completion reports to the parent terminal.
