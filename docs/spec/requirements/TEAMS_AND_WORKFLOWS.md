# 5. Teams and Workflows

- A team defines a group of bots and their collaboration workflow. Bots can join multiple teams, and teams with identical members can differ by workflow.
- Only bot and team nodes exist. A bot node launches a bot session; a team node calls another team and receives its final result. Callers use the called team's input/output contract, not its internals.
- Each step specifies the responsible bot or team, inputs, scope, completion and decision criteria, outputs, and handoff per result. Handoffs target workflow steps or endpoints, not bot names. One bot can fill multiple roles on a team.
- A workflow has one start; every branch reaches a declared endpoint. Multiple endpoints are allowed. No back edges outside explicit loops or recursive team calls such as `A → B → A`. Loops may call the same team repeatedly.
- A loop is a rule, not a node type. Specify its region, pass condition, iteration limit (including the first), pass path, and limit path. The limit path cannot reenter the loop, even via another team.
- Example: Run `revision team → evaluation bot` up to 10 times. Scores of 80 or more pass immediately, even on iteration 10. Below 80, revise only after iterations 1–9; at 10 take the predefined non-pass path. Execution failure and invalid output are distinct from scores below the threshold. The bot evaluates; the Rust core validates results and manages branching, handoffs, and iteration counts.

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
