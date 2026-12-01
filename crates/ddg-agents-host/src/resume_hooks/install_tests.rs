use super::*;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
};

#[test]
fn hook_version_floors_compare_numeric_components() {
    for (id, outputs) in [
        ("pi", ["pi 1.6.99", "1.7.0", "pi 1.7.1", "v1.10.0", "2.0.0"]),
        (
            "antigravity",
            [
                "agy 1.4.99",
                "1.5.0",
                "Antigravity CLI 1.5.1",
                "agy 1.10.0",
                "2.0.0",
            ],
        ),
        (
            "codex",
            [
                "codex-cli 0.169.99",
                "codex-cli 0.170.0",
                "codex-cli 0.170.1",
                "0.171.0",
                "1.0.0",
            ],
        ),
        (
            "claude-code",
            [
                "0.99.99 (Claude Code)",
                "1.0.0 (Claude Code)",
                "1.0.1 (Claude Code)",
                "1.1.0",
                "2.0.0",
            ],
        ),
        ("opencode", ["1.99.99", "2.0.0", "opencode 2.2.0", "v2.10.0", "3.0.0"]),
    ] {
        assert!(!compatible_version(id, outputs[0]), "{id}: {}", outputs[0]);
        for output in &outputs[1..] {
            assert!(
                compatible_version(id, &format!("{output}\r\n")),
                "{id}: {output}"
            );
        }
    }
    assert!(!compatible_version("opencode", "2.0.0-rc.1"));
}

#[test]
fn hook_versions_reject_malformed_or_ambiguous_output() {
    for output in [
        "",
        "pi",
        "pi 1.7",
        "pi 1..7",
        "pi 1.7.0.1",
        "pi 01.7.0",
        "pi 1.07.0",
        "pi +1.7.0",
        "pi 1.7.-0",
        "pi ١.٧.٠",
        "pi 18446744073709551616.7.0",
        "pi 1.7.0-rc.1",
        "pi 1.7.0+local",
        "pi 1.7.0\0",
        "pi 1.7.0 2.0.0",
        "pi 1.7.0\n1.7.0",
        "warning: pi 1.7.0",
        "codex-cli 1.7.0",
        "pi 1.7.0 (Claude Code)",
    ] {
        assert!(!compatible_version("pi", output), "{output:?}");
    }
    assert!(!compatible_version(
        "claude-code",
        "1.0.0 (Claude Code) 2.1.0"
    ));
}

#[test]
fn snapshot_conflicts_and_symlinks_never_replace_user_config() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(crate::paths::random_hex());
    fs::create_dir(&root).unwrap();
    let path = root.join("settings.json");
    fs::write(&path, "{}").unwrap();
    let location = Location::new(&path, false).unwrap();
    let old = location.snapshot().unwrap().unwrap();
    fs::write(&path, "{\"user\":true}").unwrap();
    assert!(
        location
            .commit(Some(&old), Some(b"{}"), 0o600, true)
            .is_err()
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "{\"user\":true}");
    let locked = Location::new(&path, false).unwrap();
    let old = locked.snapshot().unwrap().unwrap();
    location
        .commit(Some(&old), Some(b"{}"), 0o600, true)
        .unwrap();
    let backup = fs::read_dir(&root)
        .unwrap()
        .map(Result::unwrap)
        .find(|e| e.file_name().to_string_lossy().ends_with(".bak"))
        .unwrap();
    assert_eq!(
        fs::read_to_string(backup.path()).unwrap(),
        "{\"user\":true}"
    );
    assert_eq!(
        backup.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let link = root.join("some-link");
    symlink(&path, &link).unwrap();
    assert!(inspect(&link).is_err());
    assert!(Location::new(&link.join("nested/settings.json"), true).is_err());
    assert!(decode(br#"{"hooks":{},"hooks":{}}"#).is_err());
    fs::remove_dir_all(&root).unwrap();
}
