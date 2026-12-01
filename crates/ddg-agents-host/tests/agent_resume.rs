#![cfg(unix)]

mod common;

use common::HostSandbox;
use ddg_agents_proto::{host::*, terminal::PtyListResult};
use serde_json::{Value, json};
use std::{
    fs,
    process::{Command, Stdio},
};

const ID: &str = "synthetic-private-id";
const NONCE: &str = "synthetic-private-nonce";

#[test]
fn bridge_binding_survives_reconcile_but_never_launches_an_unverified_conversation() {
    let mut sb = HostSandbox::new("agent-resume");
    sb.start_host();
    let mut host = sb.connect();
    assert!(
        host.hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!(FEATURE_AGENT_RESUME_V1))
    );
    let room: RoomCreateResult = host.call("host.room_create", json!({"cols":80,"rows":24,
        "executor":{"kind":"command","argv":["/bin/sh","-c",
            "printf 'TOKEN:%s\\nSECRET:%s\\nROOM:%s\\n' \"${DDG_SESSION_TOKEN%.*}\" \"${DDG_SESSION_TOKEN##*.}\" \"$DDG_ROOM_ID\"; exec /bin/cat"]}})).unwrap();
    let id = &room.room.tabs[0].id;
    let (session_token, _) = sb.get_token(id);
    let cwd = sb.space.canonicalize().unwrap();
    let run_bridge = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ddg-host"));
        sb.configure(&mut cmd);
        cmd.args(args)
            .env("DDG_HOST_SOCK", sb.run.join("host.sock"))
            .env("DDG_SESSION_TOKEN", &session_token)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    };
    let binding_args = [
        "session",
        "bind-agent",
        "--provider",
        "pi",
        "--conversation-id",
        ID,
        "--cwd",
        cwd.to_str().unwrap(),
        "--launch-mode",
        "interactive_shell",
        "--invocation-nonce",
        NONCE,
    ];
    let bound = run_bridge(&binding_args);
    assert!(
        bound.status.success(),
        "{}",
        String::from_utf8_lossy(&bound.stderr)
    );
    let bound: SessionBindAgentResult = serde_json::from_slice(&bound.stdout).unwrap();
    assert_eq!(bound.resume.availability, ResumeAvailability::Unavailable);
    assert_eq!(bound.resume.reason.as_deref(), Some("resume_unverified"));
    let guarded = run_bridge(&["session", "unbind-agent", "--invocation-nonce", "previous"]);
    assert!(guarded.status.success());
    assert!(
        !serde_json::from_slice::<SessionUnbindAgentResult>(&guarded.stdout)
            .unwrap()
            .unbound
    );
    for args in [
        vec!["session", "unbind-agent", id],
        vec!["session", "unbind-agent", "--host", "local"],
        vec!["session", "unbind-agent", "--token", "must-not-echo"],
    ] {
        let denied = run_bridge(&args);
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&denied.stderr).contains("must-not-echo"));
    }
    let mut self_conn = sb.connect();
    let token: SessionUnbindAgentResult = self_conn
        .call(
            "host.session_unbind_agent",
            json!({"session_token":session_token,"invocation_nonce":"previous"}),
        )
        .unwrap();
    assert!(!token.unbound);
    assert!(
        self_conn
            .call::<Value>("host.resume_policy_get", json!({}))
            .is_err()
    );
    assert!(
        host.call::<Value>("host.session_unbind_agent", json!({}))
            .is_err()
    );
    drop(self_conn);
    drop(host);

    sb.stop_host_and_terminal();
    let file = sb.state.join("catalog.json");
    let mut disk: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    // Even malformed/secret-bearing projection must be stripped, not used or cause a reset.
    disk["rooms"][0]["tabs"][0]["resume"] = json!({"bogus":ID,"binding_rev":"wrong type"});
    fs::write(&file, serde_json::to_vec(&disk).unwrap()).unwrap();
    sb.start_core();
    sb.start_host();
    let mut host = sb.connect();
    let catalog = host.catalog().catalog;
    let tab = &catalog.rooms[0].tabs[0];
    assert_eq!(tab.id, *id);
    assert_eq!(tab.resume, Some(bound.resume.clone()));
    assert_eq!(tab.runtime, TabRuntimeState::StoppedAfterReboot);
    let snap: RecoverySnapshotResult = host.call("host.recovery_snapshot", json!({})).unwrap();
    assert!(
        snap.recovery_epoch.is_none(),
        "daemon restart is not an OS reboot"
    );
    assert_eq!(snap.candidates[0].resume, tab.resume);
    let policy: ResumePolicyGetResult = host.call("host.resume_policy_get", json!({})).unwrap();
    assert_eq!(policy.policy, ResumePolicy::DefaultNativeBatch);
    assert!(!policy.remote_auto_resume_approved);

    let p = json!({"tab_id":id,"expected_run_generation":1,"expected_binding_rev":bound.resume.binding_rev,
        "cols":80,"rows":24,"default_size":true,"trigger":"manual"});
    let denied = host
        .call::<Value>("host.tab_resume", p.clone())
        .unwrap_err();
    assert!(format!("{denied:?}").contains("resume_unverified"));
    for (field, value) in [
        ("argv", json!([ID])),
        ("host_id", json!(ID)),
        ("target", json!(NONCE)),
    ] {
        let mut invalid = p.clone();
        invalid[field] = value;
        let denied = host.call::<Value>("host.tab_resume", invalid).unwrap_err();
        let diagnostic = format!("{denied:?}");
        assert!(diagnostic.contains("invalid resume parameters"));
        assert!(!diagnostic.contains(ID) && !diagnostic.contains(NONCE));
    }
    let mut term = sb.terminal();
    let live: PtyListResult = term.call("pty.list", json!({})).unwrap();
    assert!(live.ptys.is_empty());
    let private = sb.state.join("agent_resume.json");
    let private_before = fs::read_to_string(&private).unwrap();
    assert!(private_before.contains(ID) && private_before.contains(NONCE));
    for public in [
        fs::read_to_string(&file).unwrap(),
        json!(catalog).to_string(),
        json!(snap).to_string(),
    ] {
        assert!(!public.contains(ID) && !public.contains(NONCE));
    }
    host.call::<TabCloseResult>("host.tab_close", json!({"tab_id":id}))
        .unwrap();
    let after = fs::read_to_string(private).unwrap();
    assert!(!after.contains(ID) && !after.contains(NONCE));
}

#[test]
fn verified_epoch_dispatches_five_fixture_ptys_without_passive_launches() {
    use common::{eventually, executor};
    use std::os::unix::fs::PermissionsExt;

    let mut sb = HostSandbox::new("resume-batch");
    let root = sb.root.canonicalize().unwrap();
    let home = root.join("fixture-home");
    let bin = root.join("bin");
    let pi = root.join("pi");
    let cwd = sb.space.canonicalize().unwrap();
    let project = pi.join("sessions").join(format!("--{}--", cwd.to_str().unwrap().trim_start_matches('/').replace('/', "-")));
    for path in [&home, &bin, &project] { fs::create_dir_all(path).unwrap(); }
    let binary = bin.join("pi");
    fs::write(&binary, r#"#!/bin/sh
[ "$#" -eq 2 ] && [ "$1" = --session ] || exit 9
printf 'fixture-resumed\n'
exec /bin/cat
"#).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let oc_binary = bin.join("opencode");
    fs::write(&oc_binary, r#"#!/bin/sh
[ "$#" -eq 2 ] && [ "$1" = --session ] && [ "$2" = ses_0123456789ab0123456789ABcd ] || exit 9
printf 'fixture-opencode-resumed\n'
exec /bin/cat
"#).unwrap();
    fs::set_permissions(&oc_binary, fs::Permissions::from_mode(0o700)).unwrap();
    let configure = |command: &mut Command| {
        command.env("HOME", &home).env("PI_CODING_AGENT_DIR", &pi)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    };
    sb.start_core();
    sb.start_host_with(configure);
    let mut host = sb.connect();
    let mut targets = Vec::new();
    let mut fixtures = Vec::new();
    let oc_id = "ses_0123456789ab0123456789ABcd";
    for i in 1..=6 {
        let (provider, id) = if i == 6 {
            ("opencode", oc_id.to_owned()) // Deliberately do not seed a conversation record.
        } else {
            let id = format!("00000000-0000-4000-8000-{i:012}");
            let file = project.join(format!("fixture_{id}.jsonl"));
            let header = json!({"type":"session","version":3,"id":id,"cwd":cwd}).to_string();
            fs::write(&file, &header).unwrap();
            fixtures.push((id.clone(), file, header));
            ("pi", id)
        };
        let room: RoomCreateResult = host.call("host.room_create", json!({"cols":80,"rows":24,
            "executor":executor("exec /bin/cat")})).unwrap();
        let tab = &room.room.tabs[0];
        let (token, _) = sb.get_token(&tab.id);
        let mut bridge = sb.connect();
        let bound: SessionBindAgentResult = bridge.call("host.session_bind_agent", json!({"session_token":token,
            "provider":provider,"conversation_id":id,"canonical_cwd":cwd,"launch_mode":"interactive_shell",
            "invocation_nonce":"fixture-bind"})).unwrap();
        assert_eq!(bound.resume.availability, ResumeAvailability::Ready);
        targets.push(RecoveryTarget { tab_id: tab.id.clone(), expected_run_generation: 1,
            expected_binding_rev: bound.resume.binding_rev });
    }
    let fifth = &targets[4];
    host.call::<TabSetResumeExcludedResult>("host.tab_set_resume_excluded", json!({"tab_id":fifth.tab_id,
        "expected_run_generation":1,"expected_binding_rev":fifth.expected_binding_rev,"auto_resume_excluded":true})).unwrap();
    drop(host);
    sb.stop_host_and_terminal();
    // Seed a prior boot observation; only the test file is synthetic. Host,
    // authorization, adapter preflight, Core, holder and PTYs are the real path.
    let policy_file = sb.state.join("resume_policy.json");
    let mut policy: Value = serde_json::from_slice(&fs::read(&policy_file).unwrap()).unwrap();
    policy["observed_boot"] = json!("00000000-0000-4000-8000-000000000001");
    fs::write(&policy_file, policy.to_string()).unwrap();
    sb.start_core();
    sb.start_host_with(configure);
    let mut host = sb.connect();
    let mut second = sb.connect();
    let mut term = sb.terminal();
    let snap = |client: &mut common::HostClient| client.call::<RecoverySnapshotResult>("host.recovery_snapshot", json!({})).unwrap();
    let snapshot = snap(&mut host);
    let epoch = snapshot.recovery_epoch.unwrap();
    assert_eq!(snapshot.candidates.len(), 6);
    let mut request = RecoveryStartParams { recovery_epoch: epoch.clone(), intent: RecoveryStartIntent::Countdown,
        targets: targets.clone(), cols:80, rows:24, default_size:false };
    let mut remote = sb.bridge();
    assert!(remote.call::<RecoveryStartResult>("host.recovery_start", json!(request)).is_err());
    let mut direct = json!({"tab_id": targets[0].tab_id, "expected_run_generation": 1,
        "expected_binding_rev": targets[0].expected_binding_rev, "recovery_epoch": epoch,
        "cols":80,"rows":24,"default_size":false,"trigger":"native_batch"});
    assert!(remote.call::<TabResumeResult>("host.tab_resume", direct.clone()).is_err());
    direct["intent"] = json!("operator_click");
    assert!(remote.call::<TabResumeResult>("host.tab_resume", direct).is_err());
    assert!(second.call::<Value>("host.tab_attach", json!({"tab_id":fifth.tab_id,"want_control":false,"cols":80,"rows":24})).is_err());
    assert_eq!(second.catalog().catalog.rooms.len(), 6);
    assert!(term.call::<PtyListResult>("pty.list", json!({})).unwrap().ptys.is_empty());

    fs::remove_file(&fixtures[0].1).unwrap();
    let state = |client: &mut common::HostClient| snap(client).candidates.into_iter()
        .find(|t| t.tab_id == targets[0].tab_id).unwrap().resume.unwrap().availability;
    assert!(matches!(state(&mut host), ResumeAvailability::Stale | ResumeAvailability::Unavailable));
    fs::write(&fixtures[0].1, &fixtures[0].2).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(state(&mut host), ResumeAvailability::Unavailable);
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(state(&mut host), ResumeAvailability::Ready);

    request.intent = RecoveryStartIntent::OperatorClick;
    let launch = remote.call::<RecoveryStartResult>("host.recovery_start", json!(request)).unwrap();
    assert_eq!(launch.queued_tab_ids.len(), 5);
    if let Ok(duplicate) = second.call::<RecoveryStartResult>("host.recovery_start", json!(request)) {
        assert!(duplicate.queued_tab_ids.is_empty());
    }
    let live = eventually(|| {
        let list: PtyListResult = term.call("pty.list", json!({})).unwrap();
        (list.ptys.len() == 5).then_some(list.ptys)
    });
    for (i, t) in targets.iter().enumerate().filter(|(i, _)| *i != 4) {
        assert!(live.iter().any(|p| p.session_id == t.tab_id && p.run_generation == 2));
        eventually(|| {
            let output: Value = term.call("session.read_screen", json!({"session_id":t.tab_id,"lines":24,"max_bytes":8192})).ok()?;
            let marker = if i == 5 { "fixture-opencode-resumed" } else { "fixture-resumed" };
            output["text"].as_str()?.contains(marker).then_some(())
        });
    }
    eventually(|| (snap(&mut host).candidates.len() == 1).then_some(()));
    for id in fixtures.iter().map(|(id, _, _)| id.as_str()).chain([oc_id]) {
        for public in [json!(launch).to_string(), json!(snap(&mut host)).to_string(),
            fs::read_to_string(&policy_file).unwrap(), fs::read_to_string(sb.state.join("catalog.json")).unwrap()] {
            assert!(!public.contains(id));
        }
    }
    host.call::<RecoveryCancelResult>("host.recovery_cancel", json!({"recovery_epoch":epoch})).unwrap();
    assert_eq!(term.call::<PtyListResult>("pty.list", json!({})).unwrap().ptys.len(), 5);
    let policy: ResumePolicyGetResult = remote.call("host.resume_policy_get", json!({})).unwrap();
    assert!(!policy.remote_auto_resume_approved);
    drop((host, second, term, remote));
    sb.stop_host();
    sb.start_host_with(configure);
    let mut reopened = sb.connect();
    assert!(snap(&mut reopened).cancelled);
    assert_eq!(snap(&mut reopened).recovery_epoch.as_deref(), Some(epoch.as_str()));
    assert!(reopened.call::<RecoveryStartResult>("host.recovery_start", json!(request)).is_err());
}
