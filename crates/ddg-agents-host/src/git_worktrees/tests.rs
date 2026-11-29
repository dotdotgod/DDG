use super::*;

#[test]
fn porcelain_preserves_paths_fields_and_quoted_legacy_reasons() {
    let sha = "a".repeat(40);
    let path = "/path with spaces/한글\nname ending with space ";
    let nul = format!(
        "worktree {path}\0HEAD {sha}\0branch refs/heads/main\0locked 한글\nreason\0\0worktree /gone\0HEAD {sha}\0detached\0prunable\0\0"
    );
    let old = format!(
        "worktree {path}\nHEAD {sha}\nbranch refs/heads/main\nlocked \"\\355\\225\\234\\352\\270\\200\\nreason\"\n\nworktree /gone\nHEAD {sha}\ndetached\nprunable\n\n"
    );
    let items = parse_inventory(nul.as_bytes(), true).unwrap();
    assert_eq!(items, parse_inventory(old.as_bytes(), false).unwrap());
    assert_eq!(items[0].path, path);
    assert_eq!(items[0].branch.as_deref(), Some("main"));
    assert_eq!(items[0].locked.as_deref(), Some("한글\nreason"));
    assert_eq!(items[1].prunable.as_deref(), Some(""));
    assert!(items[0].is_main && items[1].detached && !items[1].is_main);
    assert_eq!(unquote(b"\"\\177\\\\\"", false).unwrap(), "\u{7f}\\");
    for (raw, nul) in [
        (&nul[..nul.len() - 1], true),
        (&old[..old.len() - 1], false),
    ] {
        assert!(parse_inventory(raw.as_bytes(), nul).is_err());
    }
    assert!(parse_inventory(b"", true).is_err());
    assert!(parse_inventory(b"worktree /repo\0detached\0\0", true).is_err());
    assert!(parse_inventory(b"worktree /repo\0bare\0\0", true).unwrap()[0].bare);
}

#[tokio::test]
async fn git_runner_enforces_deadlines_output_caps_and_never_forwards_stderr() {
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let root = Scratch(std::env::temp_dir().join(format!("git-{}", crate::paths::random_hex())));
    std::fs::create_dir(&root.0).unwrap();
    run(&root.0, false, &["init", "--quiet", "-b", "main"], READ)
        .await
        .unwrap()
        .checked(None)
        .unwrap();
    let err = run(
        &root.0,
        false,
        &["-c", "alias.ddg-test=!sleep 20", "ddg-test"],
        Duration::from_millis(100),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.1, "Git command timed out");
    let err = run(
        &root.0,
        false,
        &["-c", "alias.ddg-test=!head -c 600000 /dev/zero", "ddg-test"],
        READ,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.1, "Git output exceeded its limit");
    let err = run(
        &root.0,
        false,
        &[
            "-c",
            "alias.ddg-test=!echo fixture-secret >&2; exit 1",
            "ddg-test",
        ],
        READ,
    )
    .await
    .unwrap()
    .checked(None)
    .unwrap_err();
    assert_eq!(err.1, "Git worktree command failed");
}
