# 4. Agent Runners, Terminal Communication, and Run Conditions

- Use existing runners such as Pi, Claude Code, or Codex, not a custom engine. Each bot specifies its runner; DDG Agents launches it on the space's machine.
- Keep bot roles, skills, and input/output contracts separate from runners. Pass task instructions and settings to the chosen runner; accept its result as a common task response for session and workflow management.
- Bots communicate through the terminal. Separate human-readable logs from machine-readable messages; logs alone cannot establish completion.
- Requests carry a task ID, instructions, inputs, and completion criteria. Responses carry the same ID, status, structured results, and any required artifact references. DDG Agents validates and routes results by team rules.
- Bots and teams can run manually, on a specific trigger, or always on. Tie conditions to the target and space. Always-on mode keeps accepting requests; individual team runs still start and end.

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
