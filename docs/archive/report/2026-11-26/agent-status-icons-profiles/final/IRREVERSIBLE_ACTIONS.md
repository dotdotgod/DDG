## 3. Decisions on irreversible actions

| Action | Impact and why it is irreversible | Execution status | Approval and permission conditions |
|---|---|---|---|
| Merge into `main` and remote `git push` | Changes branch history and publishes it remotely | **Not run** | No `.git` in the workspace; explicit user approval required. Writing the report and archiving do not authorize the merge. |
| Changes to remote production hosts or real `~/.config/ddg` | Affects user settings and sessions | **Not run (out of scope)** | All real-environment scenarios ran only in isolation using `mktemp -d` and loopback Docker, with full cleanup afterward. |

---
