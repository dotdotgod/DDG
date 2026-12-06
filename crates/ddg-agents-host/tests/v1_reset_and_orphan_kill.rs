#![cfg(unix)]

mod common;

use common::{HostSandbox, eventually};
use ddg_agents_proto::host::TabRuntimeState;
use ddg_agents_proto::terminal::{PtyListResult, PtySpawnResult};
use serde_json::{Value, json};
use std::fs;
use std::{os::unix::fs::PermissionsExt, process::Command};

const HOST: &str = env!("CARGO_BIN_EXE_ddg-host");

#[test]
fn cold_v1_rejection_leaves_catalog_and_backup_untouched_without_starting_terminal() {
    let sandbox = HostSandbox::new("v1-cold");
    let catalog = sandbox.state.join("catalog.json");
    let backup = sandbox.state.join("catalog.json.v1.bak.42");
    let source = br#"{"schema_version":1,"rooms":[{"id":1,"tabs":[{"id":1}]}]}"#;
    fs::write(&catalog, source).unwrap();
    fs::write(&backup, b"existing backup").unwrap();
    let terminal = sandbox.root.join("mock-terminal");
    let attempted = sandbox.root.join("terminal-start-attempted");
    fs::write(&terminal, "#!/bin/sh\n: > \"$ATTEMPTED\"\nexit 1\n").unwrap();
    fs::set_permissions(&terminal, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(HOST);
    sandbox.configure(cmd.arg("serve"));
    let output = cmd
        .env("DDG_TERMINAL_SERVER_BIN", terminal)
        .env("ATTEMPTED", &attempted)
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let err = String::from_utf8(output.stderr).unwrap();
    for expected in [
        "legacy_migration_required",
        "no longer reset automatically",
        "left unchanged",
        "manually back up and move catalog.json aside",
        catalog.to_str().unwrap(),
    ] {
        assert!(err.contains(expected), "{err}");
    }
    assert!(!attempted.exists());
    assert!(fs::read_dir(&sandbox.run).unwrap().next().is_none());
    assert_eq!(fs::read(catalog).unwrap(), source);
    assert_eq!(fs::read(backup).unwrap(), b"existing backup");
    let mut names: Vec<_> = fs::read_dir(&sandbox.state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["catalog.json", "catalog.json.v1.bak.42", "host-start.lock", "host.lock"]);
}

#[test]
fn v2_startup_and_reconnect_kill_orphans_and_preserve_live_session_identity() {
    let mut sandbox = HostSandbox::new("v2-orphans");
    let backup = "catalog.json.v1.bak.42";
    fs::write(
        sandbox.state.join("catalog.json"),
        serde_json::to_vec(&json!({"schema_version":2,"host_id":"existing","rooms":[],"v1_backup_file":backup})).unwrap(),
    ).unwrap();
    fs::write(sandbox.state.join(backup), b"existing backup").unwrap();
    sandbox.start_core();
    let spawn_orphan = |sandbox: &HostSandbox| -> PtySpawnResult {
        sandbox.terminal().call(
            "pty.spawn",
            json!({"cols":80,"rows":24,"argv":["/bin/cat"]}),
        ).unwrap()
    };
    let orphan = spawn_orphan(&sandbox);
    assert!(sandbox.terminal().call::<PtyListResult>("pty.list", json!({})).unwrap()
        .ptys.iter().any(|pty| pty.pty_id == orphan.pty_id && pty.session_id.is_empty()));

    sandbox.start_host();
    let mut host = sandbox.connect();
    let subscription = host.catalog();
    assert!(subscription.catalog.rooms.is_empty());
    assert_eq!(subscription.reset_notice.unwrap().backup_file, backup);
    assert_eq!(fs::read(sandbox.state.join(backup)).unwrap(), b"existing backup");
    assert!(sandbox.terminal().call::<PtyListResult>("pty.list", json!({})).unwrap().ptys.is_empty());

    let visible = host.visible();
    let tab = &visible.room.tabs[0];
    assert!(host.catalog().reset_notice.is_none());
    let second_orphan = spawn_orphan(&sandbox);
    sandbox.crash_core();
    eventually(|| host.call::<Value>("ping", json!({})).ok());
    let ptys: PtyListResult = sandbox.terminal().call("pty.list", json!({})).unwrap();
    assert!(!ptys.ptys.iter().any(|p| p.pty_id == second_orphan.pty_id));
    let restored = host.catalog();
    assert_eq!(restored.catalog.rooms[0].tabs[0].id, tab.id);
    assert_eq!(
        restored.catalog.rooms[0].tabs[0].run_generation,
        tab.run_generation
    );
    assert!(matches!(
        restored.catalog.rooms[0].tabs[0].runtime,
        TabRuntimeState::Running { .. }
    ));
}
