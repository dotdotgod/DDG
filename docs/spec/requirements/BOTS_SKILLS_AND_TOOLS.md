# 3. Bots, Skills, and Tools

- Bots exist independently of teams. Each has agent Markdown (role, principles, restrictions), skill configuration (procedures, examples), and an input/output contract shared by standalone and team runs.
- Register skills and tools (such as MCP and CLI) centrally; assign skill versions and tool permissions per bot. Sessions, including bots in called teams, use their own assignments. Skill edits cannot expand tool permissions.
- Sessions of one bot can propose skill changes concurrently. Record the baseline version, changes, and source session; compare against the current version to avoid overwrites. Approved versions apply from that bot's next session, leaving active sessions and other bots' assignments unchanged.
- Keep team- or space-only instructions in that scope; avoid unnecessary edits to shared bot skills.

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
