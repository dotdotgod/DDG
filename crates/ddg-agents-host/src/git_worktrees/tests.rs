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

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("git-{}", crate::paths::random_hex()));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

async fn git(dir: &Path, args: &[&str]) {
    run(dir, false, args, READ)
        .await
        .unwrap()
        .checked(None)
        .unwrap();
}

#[tokio::test]
async fn status_excludes_primary_records_but_keeps_linked_main_branch() {
    let root = Scratch::new();
    let root_path = canonical(&root.0).unwrap();
    for (label, bare) in [("primary", false), ("bare.git", true)] {
        let repo_path = root_path.join(label);
        std::fs::create_dir(&repo_path).unwrap();
        if bare {
            git(&repo_path, &["init", "-q", "--bare", "-b", "trunk"]).await;
            let source = path_text(&root_path.join("primary")).unwrap();
            git(&repo_path, &["fetch", &source, "trunk:refs/heads/trunk"]).await;
        } else {
            git(&repo_path, &["init", "-q", "-b", "trunk"]).await;
            git(
                &repo_path,
                &[
                    "-c", "user.name=Fixture", "-c", "user.email=test@example.org",
                    "-c", "commit.gpgSign=false", "commit", "--allow-empty", "-qm", "initial",
                ],
            ).await;
        }
        let repo = resolve_repo(&repo_path)
            .await
            .map_err(|err| err.failure)
            .unwrap();
        assert_eq!(repo.label, label);
        let raw = inventory(&repo.common_dir).await.unwrap();
        assert_eq!(raw.len(), 1);
        assert!(raw[0].is_main);
        assert_eq!(raw[0].bare, bare);
        assert_eq!(raw[0].branch.as_deref(), if bare { None } else { Some("trunk") });
        let empty = status(&repo).await;
        assert_eq!(empty.repo_id, repo.id);
        assert_eq!(empty.status, RepoWorktreesStatus::Ok { items: vec![] });

        let linked = root_path.join(format!("{label}-linked"));
        let linked_path = path_text(&linked).unwrap();
        git(
            &repo_path,
            &["worktree", "add", "-q", "-b", "main", &linked_path, "trunk"],
        ).await;
        let linked_repo = resolve_repo(&linked)
            .await
            .map_err(|err| err.failure)
            .unwrap();
        assert_eq!(linked_repo, repo);
        let raw = inventory(&repo.common_dir).await.unwrap();
        assert_eq!(raw.len(), 2);
        assert!(raw[0].is_main && !raw[1].is_main);
        assert_eq!(raw[1].path, linked_path);
        assert_eq!(raw[1].branch.as_deref(), Some("main"));
        assert_eq!(
            status(&repo).await.status,
            RepoWorktreesStatus::Ok { items: vec![raw[1].clone()] },
        );
    }
}

#[tokio::test]
async fn git_runner_enforces_deadlines_output_caps_and_never_forwards_stderr() {
    let root = Scratch::new();
    git(&root.0, &["init", "--quiet", "-b", "main"]).await;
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
