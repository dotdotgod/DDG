use super::*;

pub(super) fn candidate(a: &Account, b: &Binding) -> Option<Vec<String>> {
    let id = &b.conversation_id;
    let cwd = &b.canonical_cwd;
    if !full_uuid(id) || !canonical_dir(cwd) {
        return None;
    }
    let root = a.claude.join("projects");
    let project = root.join(cwd.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    if !local_dir(&root)
        || !local_dir(&project)
        || b.store_scope
            .as_deref()
            .is_some_and(|s| Some(s) != root.to_str() && Some(s) != project.to_str())
    {
        return None;
    }
    let h = header(&project.join(format!("{id}.jsonl")))?;
    (h["sessionId"] == id.as_str() && h["cwd"] == cwd.as_str() && h["isSidechain"] != true)
        .then_some(())?;
    argv(a, "claude", "--resume", id)
}
