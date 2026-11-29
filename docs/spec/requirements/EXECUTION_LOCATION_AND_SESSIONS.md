# 2. Execution Location and Sessions

| Concept | Definition |
|---|---|
| `Machine` | Local or remote host running a bot |
| `Space` | Absolute directory path on one machine; identical paths on different machines are distinct |
| `Session` | Bot instance running in a space, with a unique ID, execution state, and result |
| Team run | Record of one team workflow execution in a space, distinct from a bot session |

The space sets the host and initial working directory (`cwd`). Check the path on that host and fail the run if inaccessible. The `cwd` is not a file-access security boundary. A disconnect alone does not mean the session ended.

A session can reference its parent. Parents can pass instructions and necessary context; children do not inherit tool permissions or secrets. Parent links identify who requested a run; workflow links route its result. Calling a team alone must not create a fake bot session.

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
