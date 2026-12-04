# 2. Execution Location and Sessions

| Concept | Definition |
|---|---|
| `Machine` | Local or remote host running a bot |
| `Space` | Absolute directory path on one machine; identical paths on different machines are distinct |
| `Session` | Bot instance running in a space, with a unique ID, execution state, and result |
| Team run | Record of one team workflow execution in a space, distinct from a bot session |

The space sets the host and initial working directory (`cwd`). Check the path on that host and fail the run if inaccessible. The `cwd` is not a file-access security boundary. A disconnect alone does not mean the session ended.

A session can reference its parent. Parents can pass instructions and necessary context; children do not inherit tool permissions or secrets. Parent links identify who requested a run; workflow links route its result. Calling a team alone must not create a fake bot session.

In Native, tab close (`×` or `⌘+W` / `Ctrl+W`) and Background Peek **End session** are explicit termination actions and do not ask for confirmation. Closing a running non-plugin session on a cascade-capable host recursively ends its eligible running hidden background descendants on that host. Traversal stops at promoted (visible), plugin-owned, remote, stopped, or busy sessions. The host uses the sessions published when it selects the close targets; later additions are not rescanned. If an older host lacks cascade support and Native knows of an eligible running background child, Native must block the close and offer an upgrade or individual termination in Peek.

**Close preview**, the close shortcut in Peek, window close, quitting Native, and disconnect only detach. CLI and in-session close, natural process exit, restart, and removal of an already stopped tab do not trigger the cascade.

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
