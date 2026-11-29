use crate::{
    args::{Action, Args},
    connect,
    output::{Error, Output, Result, cell, diagnostic, table},
    selected,
};
use ddg_agents_proto::host::{
    RepoWorktreesStatus, RoomAttachRepoParams, RoomDetachRepoParams, WorktreeBranchMode,
    WorktreeCreateParams, WorktreeListParams, WorktreeListResult, WorktreeRemoveParams,
    WorktreeRemoveResult,
};
use ddg_agents_transport::HostsConfig;
use std::fmt::Write;

pub async fn run(args: &Args<'_>, config: &HostsConfig, out: Output) -> Result {
    let host = selected(args, config)?;
    let (client, _events) = connect(host).await?;
    let room_id = args.pos[0].to_owned();
    let pos = |i: usize| args.pos[i].to_owned();
    use Action::*;
    match args.action {
        RepoAttach => {
            let result = client
                .room_attach_repo(RoomAttachRepoParams {
                    room_id,
                    path: pos(1),
                    label: args.string("label"),
                })
                .await?;
            out.show(&result, || {
                format!(
                    "Attached {} ({}) [Git directory: {}]\n",
                    cell(&result.repo.id),
                    cell(&result.repo.label),
                    cell(&result.repo.common_dir),
                )
            })
        }
        RepoDetach => {
            let repo_id = pos(1);
            let result = client
                .room_detach_repo(RoomDetachRepoParams {
                    room_id,
                    repo_id: repo_id.clone(),
                })
                .await?;
            out.show(&result, || {
                format!(
                    "Detached {} ({} tabs moved to room general); Git worktrees unchanged\n",
                    cell(&repo_id),
                    result.reclassified_tabs.len()
                )
            })
        }
        WorktreeLs => {
            let result = client
                .worktree_list(WorktreeListParams {
                    room_id,
                    repo_id: args.string("repo"),
                })
                .await?;
            out.show(&result, || render_list(&result))
        }
        WorktreeAdd => {
            let branch_mode = branch_mode(args)?;
            let result = client
                .worktree_create(WorktreeCreateParams {
                    room_id,
                    repo_id: pos(1),
                    path: pos(2),
                    branch_mode,
                })
                .await?;
            out.show(&result, || {
                format!("Created worktree {}\n", cell(&result.worktree.path))
            })
        }
        WorktreeRm => {
            let result = client
                .worktree_remove(WorktreeRemoveParams {
                    room_id,
                    repo_id: pos(1),
                    worktree_path: pos(2),
                    force_level: force_level(args),
                })
                .await?;
            out.show(&result, || render_remove(&result))
        }
        _ => unreachable!(),
    }
}

fn branch_mode(args: &Args<'_>) -> Result<WorktreeBranchMode> {
    Ok(if let Some(branch) = args.string("branch") {
        WorktreeBranchMode::ExistingBranch { branch }
    } else if let Some(branch) = args.string("new-branch") {
        WorktreeBranchMode::NewBranch {
            branch,
            start_point: args.string("from"),
        }
    } else if let Some(target) = args.string("detach") {
        WorktreeBranchMode::Detached { target }
    } else {
        return Err(Error::usage("missing worktree branch mode"));
    })
}

fn force_level(args: &Args<'_>) -> u8 {
    if args.has("force-locked") {
        2
    } else {
        u8::from(args.has("force"))
    }
}

fn render_list(result: &WorktreeListResult) -> String {
    if result.repos.is_empty() {
        return "No attached repositories\n".into();
    }
    let mut text = table(
        ["REPO_ID", "PATH", "BRANCH", "HEAD", "FLAGS"],
        result
            .repos
            .iter()
            .filter_map(|repo| match &repo.status {
                RepoWorktreesStatus::Ok { items } => Some((&repo.repo_id, items)),
                RepoWorktreesStatus::Error { .. } => None,
            })
            .flat_map(|(repo_id, items)| {
                items.iter().map(move |item| {
                    let flags = [
                        (item.is_main, "main"),
                        (item.detached, "detached"),
                        (item.bare, "bare"),
                        (item.locked.is_some(), "locked"),
                        (item.prunable.is_some(), "prunable"),
                    ];
                    [
                        repo_id.clone(),
                        item.path.clone(),
                        item.branch.as_deref().unwrap_or("-").into(),
                        item.head_sha.as_deref().unwrap_or("-").into(),
                        flags
                            .into_iter()
                            .filter_map(|(set, name)| set.then_some(name))
                            .collect::<Vec<_>>()
                            .join(","),
                    ]
                })
            }),
    );
    for repo in &result.repos {
        if let RepoWorktreesStatus::Error { code, message } = &repo.status {
            let _ = writeln!(
                text,
                "{}: {:?}: {}",
                cell(&repo.repo_id),
                code,
                diagnostic(message)
            );
        }
    }
    text
}

fn render_remove(result: &WorktreeRemoveResult) -> String {
    let path = cell(&result.removed_path);
    match (result.git_removed, result.catalog_saved) {
        (true, true) => format!(
            "Git removed worktree {path}; catalog saved ({} tabs moved to room general)\n",
            result.reclassified_tabs.len()
        ),
        (true, false) => format!(
            "Partial success: Git removed worktree {path}, but the catalog was not saved. {}. Do not retry removal.\n",
            diagnostic(
                result
                    .catalog_save_error
                    .as_deref()
                    .unwrap_or("Run worktree list to reconcile")
            )
        ),
        (false, saved) => format!("Git did not remove worktree {path} (catalog_saved={saved})\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::parse;

    fn check<T>(flags: &[&str], verb: &str, map: impl FnOnce(&Args<'_>) -> T) -> T {
        let raw = ["worktree", verb, "room", "repo", "/path"]
            .into_iter()
            .chain(flags.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        map(&parse(&raw).unwrap())
    }

    #[test]
    fn remove_partial_success_is_not_rendered_as_a_git_failure() {
        let partial: WorktreeRemoveResult = serde_json::from_value(serde_json::json!({
            "removed_path": "/tree",
            "git_removed": true,
            "catalog_saved": false,
            "catalog_save_error": "run worktree list to reconcile",
            "reclassified_tabs": [],
            "repo_worktrees": { "repo_id": "repo", "status": { "kind": "ok", "items": [] } }
        }))
        .unwrap();
        let text = render_remove(&partial);
        assert!(text.contains("Partial success: Git removed worktree /tree"));
        assert!(text.contains("catalog was not saved"));
        assert!(text.contains("Do not retry removal"));
    }

    #[test]
    fn worktree_flags_map_to_typed_requests() {
        for (flags, level) in [
            (&[][..], 0),
            (&["--force"][..], 1),
            (&["--force-locked"][..], 2),
        ] {
            assert_eq!(check(flags, "rm", force_level), level);
        }
        for (flags, expected) in [
            (
                &["--branch", "main"][..],
                WorktreeBranchMode::ExistingBranch {
                    branch: "main".into(),
                },
            ),
            (
                &["--new-branch", "dev", "--from", "main"][..],
                WorktreeBranchMode::NewBranch {
                    branch: "dev".into(),
                    start_point: Some("main".into()),
                },
            ),
            (
                &["--detach", "HEAD"][..],
                WorktreeBranchMode::Detached {
                    target: "HEAD".into(),
                },
            ),
        ] {
            assert_eq!(check(flags, "add", branch_mode).unwrap(), expected);
        }
    }
}
