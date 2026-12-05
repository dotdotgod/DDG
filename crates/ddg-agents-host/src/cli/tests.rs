use super::*;

fn args(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).into()).collect()
}

#[test]
fn refuses_tokens_and_host_all_on_every_write() {
    for flag in ["--token", "--token=secret"] {
        let err = parse(&args(&["host", "list", flag])).unwrap_err();
        assert!(!err.message.contains("secret"));
        assert!(err.message.contains("DDG_SESSION_TOKEN"));
    }
    for (group, command) in [
        ("session", "create"),
        ("session", "move"),
        ("session", "close"),
        ("session", "restart"),
        ("session", "write"),
        ("session", "screen"),
        ("msg", "send"),
    ] {
        let err = parse(&args(&[group, command, "--host", " ALL "])).unwrap_err();
        assert!(err.message.contains("only valid for session list"));
    }
}

#[test]
fn create_name_sets_fixed_name_and_initial_title_without_consuming_child_arguments() {
    let command = parse(&args(&[
        "session", "create", "--name", "별칭", "--", "cat", "--name", "--title",
    ]))
    .unwrap();
    let params: SessionCreateParams = serde_json::from_value(command.params).unwrap();
    assert_eq!(params.name.as_deref(), Some("별칭"));
    assert_eq!(params.title.as_deref(), Some("별칭"));
    assert_eq!(
        json!(params.executor)["argv"],
        json!(["cat", "--name", "--title"])
    );

    let command = parse(&args(&["session", "create", "--name="])).unwrap();
    assert_eq!(command.params, json!({"name": "", "title": ""}));
    assert!(parse(&args(&["session", "create", "--name"])).is_err());
    let err = parse(&args(&["session", "create", "--name=one", "--name=two"])).unwrap_err();
    assert!(err.message.contains("duplicate --name"));
    for options in [
        &["--title", "old"][..],
        &["--title=old"],
        &["--name=one", "--title=old"],
    ] {
        let mut argv = args(&["session", "create"]);
        argv.extend(args(options));
        let err = parse(&argv).unwrap_err();
        assert!(err.message.contains("unknown option"));
    }
    assert_eq!(parse(&args(&["session", "create"])).unwrap().params, json!({}));
}

#[test]
fn write_parses_enter_stdin_and_expected_generation() {
    let command = parse(&args(&[
        "session",
        "write",
        "ses_test",
        "--enter",
        "--stdin",
        "--expect-gen",
        "12",
    ]))
    .unwrap();
    assert!(command.stdin && command.enter);
    assert_eq!(
        command.params,
        json!({"session_id":"ses_test","expect_run_generation":12})
    );
    assert_eq!(
        parse(&args(&["msg", "send", "--to", "ses_test", "a b"]))
            .unwrap()
            .params,
        parse(&args(&["msg", "send", "ses_test", "a b"]))
            .unwrap()
            .params,
    );
}

#[test]
fn worktree_list_accepts_only_a_room() {
    let list = parse(&args(&["worktree", "ls", "--room", "room"])).unwrap();
    assert_eq!(list.method, "host.session_worktree_list");
    assert_eq!(list.params, json!({"room_id": "room"}));
    assert!(parse(&args(&["worktree", "ls", "--room", "room", "--repo", "repo"])).is_err());
}

#[test]
fn scoped_arguments_require_same_host_and_explicit_placement() {
    for args_ in [
        &[
            "session",
            "create",
            "--repo",
            "repo_id",
            "--worktree",
            "/path",
        ][..],
        &["session", "create", "--room", "room", "--repo", "repo_id"],
        &[
            "session",
            "create",
            "--room",
            "room",
            "--repo",
            "repo_id",
            "--worktree",
            "/path",
            "--host",
            "remote",
        ],
        &[
            "worktree",
            "rm",
            "--room",
            "room",
            "--repo",
            "repo_id",
            "--force-level",
            "3",
            "/path",
        ],
        &[
            "worktree", "add", "--room", "room", "--repo", "repo_id", "--branch", "b", "--detach",
            "HEAD", "/path",
        ],
    ] {
        assert!(parse(&args(args_)).is_err());
    }
    let remove = |flags: &[&str]| {
        let mut argv = args(&[
            "worktree",
            "rm",
            "--room",
            "room",
            "--repo",
            "repo_id",
            "/path with spaces",
        ]);
        argv.extend(args(flags));
        parse(&argv).unwrap()
    };
    assert_eq!(remove(&[]).params["force_level"], 0);
    assert_eq!(remove(&["--force-level", "2"]).params["force_level"], 2);
    assert_eq!(remove(&[]).method, "host.session_worktree_remove");
}

#[test]
fn print_recv_array_and_preserve_list_partial_success() {
    let command = parse(&args(&["session", "list", "--host", " ALL "])).unwrap();
    assert_eq!(command.params["host_id"], "all");
    let partial = json!({"sessions": [], "errors": [{"host_id":"offline","error": RpcError::host_offline("offline")}]});
    let mut out = Vec::new();
    print_result(&mut out, command.method, partial.clone()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), partial);
    out.clear();
    print_result(&mut out, "host.msg_recv", json!({"messages": []})).unwrap();
    assert_eq!(out, b"[]\n");
}
