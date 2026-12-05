# 8. Initial Scope and Open Decisions

- **Current execution path:** `ddg-terminal-server`, the minimal single-host server (Holder + Core 3-Tier, libghostty-vt 1.0.1, single controller, credit flow control), and `ddg-host`, the standard entry point, own PTYs and sessions. The host catalogs rooms and tabs in `catalog.json`, launches runners in the space's `cwd`, and supports `ext.<name>.*` custom backend plugins. The official GPUI client (`native/`, `ddg-native`) connects via `ddg-agents-transport` over a local Unix socket, remote OpenSSH, `docker exec -i`, or container SSHD. Window close, `⌘+Q`, and disconnect detach without stopping the PTY. Explicit Native termination via tab `×`, `⌘+W` / `Ctrl+W`, or Background Peek **End session** is modal-free and follows the [recursive close rules](EXECUTION_LOCATION_AND_SESSIONS.md). Native attempts recursive close without a capability flag. When supported it ends eligible same-host hidden background descendants; promoted, plugin-owned, and remote branches are excluded. If an older host explicitly reports that the method is unsupported, Native falls back to closing only the selected session without an upgrade prompt, leaving its background children in Peek. Peek **Close preview** and its close shortcut detach only; CLI close and natural exit do not cascade. After host reboot or container restart, reconcile the catalog with live PTYs; reconciliation itself never starts a process. Following a verified host reboot, the default Native recovery experience batch-opens the exact saved provider conversations of all verified, non-excluded tabs in visible standard rooms, as fresh interactive runs. The operator must first be shown the host, eligible tabs, exclusions and a way to stop the batch before any launch. Daemon startup, passive connections, CLI listing, read-only attach and mobile reconnect never trigger recovery. Never auto-launch hidden/background or plugin tabs, unbound shells or non-interactive commands; never replay the original executor, prompts, queued input, tool calls or approvals. If identity, eligibility or trust cannot be verified, leave the tab stopped for manual selection. A minimal base Docker runtime (`docker/`) is provided.
- **Last tab in a standard room:** Closing the last tab preserves the room when it has a user-set name or icon. The empty room remains selectable after reconnect, and a new tab opens in that same room. An automatic name or default icon alone does not keep the room. A process exiting on its own leaves an exited tab.
- **Initial scope:** Run child sessions and called teams in the caller's space. Begin with explicit sequential flows and bounded loops. Humans review skill improvements and permanent registration of temporary definitions.
- **Open decisions:** High-level adapters for non-Pi runners; structured terminal message transport format; whether processes stay alive while awaiting always-on requests; runtime enforcement of tool and file access restrictions.
- **Deferred long term (for future review):** GUI 3D rendering support and library choice.

[Back to product requirements](../REQUIREMENTS.md)

## Traceability

<!-- dotdotgod:traceability-links:start version=1 source=json-dotdotgod -->
<!-- generated: do not edit manually -->

### Traceability Links

- Related docs:
  - [docs/spec/REQUIREMENTS.md](../REQUIREMENTS.md)

<!-- dotdotgod:traceability-links:end -->

```json dotdotgod
{"kind":"spec","implementedBy":[],"verifiedBy":[],"relatedDocs":["docs/spec/REQUIREMENTS.md"],"designDecisions":[]}
```
