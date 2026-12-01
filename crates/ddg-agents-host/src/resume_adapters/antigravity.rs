use super::*;

pub(super) fn candidate(a: &Account, b: &Binding) -> Option<Vec<String>> {
    let id = &b.conversation_id;
    if !full_uuid(id) || !canonical_dir(&b.canonical_cwd) {
        return None;
    }
    let root = a.home.join(".gemini/antigravity-cli/brain");
    let root = store(b, &root)?;
    // The directory is local evidence only. It does not attest to agy's service account or workspace.
    local_dir(&root.join(id)).then_some(())?;
    argv(a, "agy", "--conversation", id)
}
