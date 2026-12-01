use super::*;

pub(super) fn candidate(a: &Account, b: &Binding) -> Option<Vec<String>> {
    let id = b.conversation_id.strip_prefix("ses_")?.as_bytes();
    // OpenCode v2 Identifier: 12 lowercase hex digits followed by 14 base62 characters.
    if id.len() != 26
        || !id[..12]
            .iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        || !id[12..].iter().all(u8::is_ascii_alphanumeric)
        || !canonical_dir(&b.canonical_cwd)
    {
        return None;
    }
    argv(a, "opencode", "--session", &b.conversation_id)
}
