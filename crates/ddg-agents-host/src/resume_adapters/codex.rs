use super::*;

pub(super) fn candidate(a: &Account, b: &Binding) -> Option<Vec<String>> {
    let id = &b.conversation_id;
    if !full_uuid(id) || !canonical_dir(&b.canonical_cwd) {
        return None;
    }
    let root = a.codex.join("sessions");
    let root = store(b, &root)?;
    let tail = format!("-{id}.jsonl");
    let path = unique_file(root, 3, |n| n.starts_with("rollout-") && n.ends_with(&tail))?;
    let h = header(&path)?;
    (h["type"] == "session_meta"
        && h["payload"]["id"] == id.as_str()
        && h["payload"]["cwd"] == b.canonical_cwd.as_str())
    .then_some(())?;
    argv(a, "codex", "resume", id)
}
