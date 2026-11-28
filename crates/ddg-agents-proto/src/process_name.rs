fn strip_suffix_ascii_case<'a>(raw: &'a str, suffix: &str) -> Option<&'a str> {
    let (stem, end) = raw.split_at_checked(raw.len().checked_sub(suffix.len())?)?;
    end.eq_ignore_ascii_case(suffix).then_some(stem)
}

/// Strips an updater backup suffix `.<9 or more ASCII digits>.old`, with an
/// optional `.exe` before or after it (ASCII case-insensitive). Call on a
/// basename before truncating it for display.
pub fn strip_update_backup_suffix(basename: &str) -> &str {
    let name = strip_suffix_ascii_case(basename, ".exe").unwrap_or(basename);
    if let Some((stem, digits)) =
        strip_suffix_ascii_case(name, ".old").and_then(|prefix| prefix.rsplit_once('.'))
        && !stem.is_empty()
        && digits.len() >= 9
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return strip_suffix_ascii_case(stem, ".exe")
            .filter(|s| !s.is_empty())
            .unwrap_or(stem);
    }
    basename
}

/// Strips a backup suffix only from automatic titles consisting of a single
/// basename, leaving other titles (including their whitespace) unchanged.
pub fn strip_bare_backup_title(raw: &str) -> &str {
    let name = raw.trim();
    if !name.is_empty() && !name.chars().any(char::is_whitespace) && !name.contains(['/', '\\']) {
        let stem = strip_update_backup_suffix(name);
        if stem != name {
            return stem;
        }
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_complete_backup_suffixes() {
        let long = "x".repeat(55);
        let backup = format!("{long}.1795852973143363000.old");
        for (raw, stem) in [
            ("agy.1795852973143363000.old", "agy"),
            ("agy.1795852973.old", "agy"),
            ("agy.1795852973143.OLD", "agy"),
            ("agy.exe.1795852973143363000.old", "agy"),
            ("agy.1795852973143363000.old.EXE", "agy"),
            ("my-tool.v2.1795852973143363000.old", "my-tool.v2"),
            (".exe.123456789.old", ".exe"),
            (&backup, &long),
        ] {
            assert_eq!(strip_update_backup_suffix(raw), stem);
            assert_eq!(strip_bare_backup_title(&format!(" {raw} ")), stem);
        }
        for raw in [
            "python3.11",
            "tool.2",
            "app.old",
            "foo.abc.old",
            "app.2024.old",
            "app.12345678.old",
            ".1795852973143363000.old",
            "app.py",
            "ddg.old.1795852973143363000",
            "agy.1795852973",
        ] {
            assert_eq!(strip_update_backup_suffix(raw), raw);
            assert_eq!(strip_bare_backup_title(raw), raw);
        }
        for title in [
            "Editing agy.1795852973143363000.old",
            " app.old ",
            "",
            "/bin/agy.1795852973.old",
        ] {
            assert_eq!(strip_bare_backup_title(title), title);
        }
    }
}
