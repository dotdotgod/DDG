# 1. Product and Boundaries

- **DDG Agents** is a multiplatform desktop app with a Rust core and an operator CLI (`ddg`). People primarily manage and review bots, teams, spaces, and sessions in the GUI. The `ddg` CLI launches sessions and agents and supports automation and operator tasks.
- Build the GUI first; add features incrementally and inspect screens directly. Keep jobs running independently of the window so users can reopen it and check progress.
- Reuse the separate `dotdotgod` CLI for project context, documents, and the document graph; don't reimplement it. Assign it as a tool to bots that need it.
- **Product goal:** Define inputs, scope, completion criteria, and handoffs so bots need little deep reasoning. DDG sets no default model, reasoning level, or option to bypass permissions or sandboxing. Users configure the default agent and run profiles in `~/.config/ddg/agents.json`.
- **Built-in preset commands:** Pi (`pi`), Antigravity (`agy`), Codex (`codex`), OpenCode (`opencode`), and Claude Code (`claude`). The target machine's terminal execution process (Holder) checks its own `PATH` without running or installing candidates. `found` means an executable exists, not that login or startup will succeed.
- **GUI:** Startup can auto-register locally detected presets, never remote ones, without changing existing profiles or the default agent. In Agent Settings under `Detected`, select a machine and explicitly add presets. `Save` applies changes; the launcher shows saved profiles only. Prevent auto-registration after deletion only for IDs the GUI records as deleted in `ui.json`.
- **CLI:** `ddg agent presets` shows detection and registration status. `ddg agent add --preset <id>` and `ddg agent add --detected` explicitly register profiles; `ddg agent ls` and `ddg run` never auto-register detected presets.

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
