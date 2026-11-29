# Irreversible-action decisions

**None during planning.** No check-in, merge, push, release, user preference change, or production update. C1 integration into `main` changes the shared baseline and requires **separate explicit approval** after reviewing evidence and scope. Choose merge or squash according to the approved policy; alternatively leave the work on a review branch. Unlike local rework, do not recover shared history by deleting it; use a follow-up revert if needed. A local revert cannot recall pushed history or deployed binaries. `git push` and release each require separate explicit approval and are not required deliverables. This report does not grant permission.

[Back to the planning report](../PLANNING.md)
