## V1/S1 — Live local operator path: PASS

Used `target/debug/{ddg,ddg-agents-host,ddg-terminal-server}`. Started holder → core → `ddg-agents-host serve` with temporary HOME and state/run/config/plugins directories. The management CLI read approval prompts in an isolated PTY and responded only for designated fixtures. `<dev>` and `<visible_demo>` below are temporary copies.

| Action | Observations and positive controls |
|---|---|
| `ddg --json -H local plugin ls` → `plugin trust frozen` | Manually placed plugin was `unapproved`, backend PID **0**. While the trust prompt was waiting, changed the original echo to `MODIFIED-ORIGINAL`, then approved. Running PID `32051` returned `FROZEN-ONLY` from the original frozen copy. |
| `plugin link <dev>` without a TTY → PTY approval → `ddg --json -H local plugin call ext.demo.echo --params '{"text":"v1"}'` | Without a TTY: `approval_required`, demo PID **0**. After PTY approval: `{"echo":"v1"}`. After changing the source, `plugin reload demo` yielded `{"echo":"v2:ok"}`. Backend PID `32067→32078`; actual PID of the same control shell tab **`32072→32072`**. |
| Manifest-only changes followed by `plugin reload` | Both adding `host_write` to demo and changing only the declared TUI `argv` in the v2 copy returned `approval_required`. The response and ready state of the previously approved instance were preserved. |
| `plugin link <visible_demo>` → `plugin call ext.visible_demo.state` → `plugin unlink visible_demo` / `plugin unlink demo` | Added only receipt logging to a temporary copy of the v2 example to compare raw envelopes. In order, created a visible room/tab, generated tab-exit activity (`done`), created a hidden tab, and created a follow-up visible tab. By the follow-up visible tab, **10** envelopes arrived (including the initial resync), with **zero** matches for hidden room/tab IDs. After unlinking, bytes of all four files across both source directories were unchanged. |
