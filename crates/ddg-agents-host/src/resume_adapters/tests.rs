use super::*;
use crate::resume_store::ResumeStore;
use ddg_agents_proto::host::{ResumeAvailability, WorktreeScope};
use serde_json::json;
use std::os::unix::fs::{PermissionsExt, symlink};

const A: &str = "11111111-1111-4111-8111-111111111111";
const B: &str = "22222222-2222-4222-8222-222222222222";

#[test]
fn readiness_and_argv_require_exact_local_preflight() {
    let root = env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(crate::paths::random_hex());
    fs::create_dir(&root).unwrap();
    let bin = root.join("bin");
    let project = root.join("project");
    let other = root.join("other");
    for p in [&bin, &project, &other] {
        fs::create_dir(p).unwrap();
    }
    let cwd = project.to_str().unwrap();
    let account = Account {
        home: root.clone(),
        pi: root.join("pi"),
        claude: root.join("claude"),
        codex: root.join("codex"),
        opencode: root.join("opencode"),
        path: vec![bin.clone()],
    };
    let seeded = |provider, id| match provider {
        "pi" => (
            account
                .pi
                .join("sessions")
                .join(format!(
                    "--{}--",
                    cwd.trim_start_matches('/').replace('/', "-")
                ))
                .join(format!("2026-10-01_{id}.jsonl")),
            Some(json!({"type":"session","version":3,"id":id,"cwd":cwd})),
        ),
        "claude-code" => (
            account
                .claude
                .join("projects")
                .join(cwd.replace(|c: char| !c.is_ascii_alphanumeric(), "-"))
                .join(format!("{id}.jsonl")),
            Some(json!({"sessionId":id,"cwd":cwd,"isSidechain":false})),
        ),
        "codex" => (
            account
                .codex
                .join("sessions/2026/10/01")
                .join(format!("rollout-2026-10-01T12-00-00-{id}.jsonl")),
            Some(json!({"type":"session_meta","payload":{"id":id,"cwd":cwd}})),
        ),
        "antigravity" => (
            account.home.join(".gemini/antigravity-cli/brain").join(id),
            None,
        ),
        _ => unreachable!(),
    };
    let registry = ResumeAdapterRegistry::with_account(Some(account.clone()));
    assert_eq!(registry.0.len(), 5);
    let mut tab: TabRecord = serde_json::from_value(json!({
        "id":"ses_fixture", "run_generation":1, "runtime":{"state":"stopped_after_reboot"}
    }))
    .unwrap();
    for (&(id, binary), flag) in
        PROVIDERS
            .iter()
            .take(4)
            .zip(["--session", "--conversation", "--resume", "resume"])
    {
        let adapter = &registry.0[id];
        let check = |tab: &TabRecord, b: &Binding, expected: Option<Vec<String>>| {
            assert!(adapter.supports(b.launch_mode));
            assert!(registry.adapter(b).is_some());
            assert_eq!(adapter.strict_open_argv(b, tab), expected);
            let mut store = ResumeStore::default();
            store.put(tab.id.clone(), b.clone()).unwrap();
            let summary = store.summary(tab, &registry).unwrap();
            assert_eq!(
                (summary.availability, summary.reason.as_deref()),
                if expected.is_some() {
                    (ResumeAvailability::Ready, None)
                } else {
                    (ResumeAvailability::Unavailable, Some("resume_unverified"))
                }
            );
        };
        let p = bin.join(binary);
        fs::write(&p, "#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        let mut b = Binding {
            provider: id.into(),
            conversation_id: A.into(),
            canonical_cwd: cwd.into(),
            store_scope: None,
            launch_mode: AgentLaunchMode::Direct,
            invocation_nonce: "synthetic".into(),
            generation: 1,
            rev: 1,
        };
        check(&tab, &b, None);
        for session in [A, B] {
            let (path, value) = seeded(id, session);
            if let Some(value) = value {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, format!("{value}\nnot inspected\n")).unwrap();
            } else {
                fs::create_dir_all(path).unwrap();
            }
        }
        for session in [A, B] {
            b.conversation_id = session.into();
            for mode in [AgentLaunchMode::Direct, AgentLaunchMode::InteractiveShell] {
                b.launch_mode = mode;
                check(
                    &tab,
                    &b,
                    Some(vec![p.to_str().unwrap().into(), flag.into(), session.into()]),
                );
            }
        }
        for bad in [
            "11111111",
            "--last",
            "../local.jsonl",
            "11111111-1111-4111-8111-11111111111g",
        ] {
            b.conversation_id = bad.into();
            check(&tab, &b, None);
        }
        b.conversation_id = A.into();
        tab.worktree_scope = Some(WorktreeScope {
            repo_id: "repo_fixture".into(),
            worktree_path: other.to_str().unwrap().into(),
        });
        check(&tab, &b, None);
        tab.worktree_scope = None;
        let link = root.join("store-link");
        symlink(seeded(id, A).0.parent().unwrap(), &link).unwrap();
        for unsafe_scope in ["../", cwd, link.to_str().unwrap()] {
            b.store_scope = Some(unsafe_scope.into());
            check(&tab, &b, None);
        }
        fs::remove_file(link).unwrap();
        b.store_scope = None;
        let (path, header) = seeded(id, A);
        if let Some(mut h) = header {
            if id == "codex" {
                h["payload"]["cwd"] = json!(other);
            } else {
                h["cwd"] = json!(other);
            }
            fs::write(&path, h.to_string()).unwrap();
            check(&tab, &b, None);
            fs::remove_file(path).unwrap();
        } else {
            fs::remove_dir(path).unwrap();
        }
        check(&tab, &b, None);
        b.conversation_id = B.into();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        check(&tab, &b, None);
    }
    let p = bin.join("opencode");
    fs::write(&p, "#!/bin/sh\nexit 99\n").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    let id = "ses_0123456789ab0123456789ABcd";
    let mut b = Binding {
        provider: "opencode".into(),
        conversation_id: id.into(),
        canonical_cwd: cwd.into(),
        store_scope: None,
        launch_mode: AgentLaunchMode::Direct,
        invocation_nonce: "fixture".into(),
        generation: 1,
        rev: 1,
    };
    assert!(!account.opencode.exists());
    for mode in [AgentLaunchMode::Direct, AgentLaunchMode::InteractiveShell] {
        b.launch_mode = mode;
        assert_eq!(registry.adapter(&b).unwrap().strict_open_argv(&b, &tab),
            Some(vec![p.to_str().unwrap().into(), "--session".into(), id.into()]));
    }
    for bad in ["--continue", "ses_short", "ses_0123456789aB0123456789ABcd",
        "ses_0123456789ab0123456789ABc/", "ses_0123456789ab0123456789ABcd\n",
        "ses_0123456789ab0123456789ABcé"] {
        b.conversation_id = bad.into();
        assert!(opencode::candidate(&account, &b).is_none());
    }
    b.conversation_id = id.into();
    b.canonical_cwd = format!("{cwd}/.");
    assert!(opencode::candidate(&account, &b).is_none());
    b.canonical_cwd = cwd.into();
    fs::remove_file(&p).unwrap();
    assert!(opencode::candidate(&account, &b).is_none());
    fs::remove_dir_all(root).unwrap();
}
