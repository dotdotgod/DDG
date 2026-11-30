# 8. Initial Scope and Open Decisions

- **Current execution path:** `ddg-terminal-server`, the minimal single-host server (Holder + Core 3-Tier, libghostty-vt 1.0.1, single controller, credit flow control), and `ddg-host`, the standard entry point, own PTYs and sessions. The host catalogs rooms and tabs in `catalog.json`, launches runners in the space's `cwd`, and supports `ext.<name>.*` custom backend plugins. The official GPUI client (`native/`, `ddg-native`) connects via `ddg-agents-transport` over a local Unix socket, remote OpenSSH, `docker exec -i`, or container SSHD. Window close, `⌘+Q`, and disconnect detach without stopping the PTY. Tab close via `×` or `⌘+W` removes the tab only after `ddg-terminal-server` confirms process exit and `reap`. After reboot or container restart, restore only the catalog list as `stopped_after_reboot`; never auto-rerun commands. A minimal base Docker runtime (`docker/`) is provided.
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
