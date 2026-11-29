# 6. Temporary Bots and Teams

- Use normal bot and team definitions; run them once, then archive them. Assign a temporary bot to one child session. A temporary team may combine existing bots or teams and include temporary bots.
- Users configure temporary teams in the GUI; bots request temporary bots or teams through the internal interface. Configuration and execution permissions are separate. Temporary definitions cannot bypass call or tool permissions.
- After success, failure, or cancellation, remove them from regular lists and runnable targets. Retain the definition used, task and step results, request origin, skill versions, and tool assignments for analysis, never secret values.
- Compare archive records for recurring roles or collaborations and draft new permanent bots or teams. Never reactivate or auto-register archives. Review any permanent team's temporary bot reference, then register the bot as permanent or replace it.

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
