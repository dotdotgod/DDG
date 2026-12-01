use super::*;

pub(super) fn candidate(a: &Account, b: &Binding) -> Option<Vec<String>> {
    let id = &b.conversation_id;
    let cwd = &b.canonical_cwd;
    if !full_uuid(id) || !canonical_dir(cwd) {
        return None;
    }
    let root = a.pi.join("sessions");
    let project = root.join(format!(
        "--{}--",
        cwd.trim_start_matches('/').replace(['/', '\\', ':'], "-")
    ));
    if !local_dir(&root)
        || !local_dir(&project)
        || b.store_scope
            .as_deref()
            .is_some_and(|s| Some(s) != root.to_str() && Some(s) != project.to_str())
    {
        return None;
    }
    let tail = format!("_{id}.jsonl");
    let path = unique_file(&project, 0, |name| name.ends_with(&tail))?;
    let h = header(&path)?;
    (h["type"] == "session"
        && h["version"] == 3
        && h["id"] == id.as_str()
        && h["cwd"] == cwd.as_str())
    .then_some(())?;
    argv(a, "pi", "--session", id)
}
