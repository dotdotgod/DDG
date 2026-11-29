## Decisions on irreversible actions
- **Related task**: `T6-C` (merge into `main` and remote `git push`); **not run** at planning time.
- **Action, impact, and why it is irreversible**: Changes base-branch history and publishes it remotely.
- **Rationale, evidence, and decision source**: Integrate the work after implementation and verification (`agent-orchestration-policy.md` §2-6).
- **Alternative and why it was rejected**: Leaving a separate branch unmerged long-term would cause it to diverge from mainline.
- **Recovery options**: Can `git revert` after merging; no forced history rewrite after pushing.
- **Approval and permissions required, and actual execution**: **Explicit user approval required** / **Not run** (the planning report is not approval).
