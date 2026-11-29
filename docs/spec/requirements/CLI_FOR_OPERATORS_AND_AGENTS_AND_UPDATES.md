# 7. CLI for Operators and Agents, and Updates

- `ddg` manages machines, rooms, sessions, agent profiles and runs, and inter-session messaging. Messaging in managed PTYs uses injected credentials; `ddg-host` provides the full session bridge.
- `ddg --version` prints the CLI version offline. `ddg update status|check|apply|rollback|config` reports status, checks, applies, rolls back, and configures GitHub Releases updates. The target defaults to `local`, ignoring the configured default machine. Only status and check accept `-H all`; config rejects `-H`.
- Apply and rollback support only local and identity-pinned SSH hosts; for containers, recommend image replacement only. Noninteractive changes require `--yes`, apply downgrades require `--allow-downgrade`, and Holder restarts affecting active PTYs separately require `--restart-sessions`. Warn on custom sources and apply the same integrity and signature checks.
- Update `--json`: one JSON object to stdout on success or failure; redact diagnostic secrets. Other commands never emit update notices or make update network requests.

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
