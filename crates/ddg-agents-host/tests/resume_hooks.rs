#![cfg(unix)]
mod common;

use common::HostSandbox;
use ddg_agents_proto::host::*;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

const STATUS: &str = "host.resume_hooks_status";
const INSTALL: &str = "host.resume_hooks_install";
const UNINSTALL: &str = "host.resume_hooks_uninstall";

#[test]
fn explicit_consent_then_merge_uninstall_and_operator_boundary() {
    let sb = HostSandbox::new("resume-hooks");
    let home = sb.root.canonicalize().unwrap().join("home");
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for (name, version) in [
        ("pi", "1.7.0"),
        ("agy", "agy 1.5.20"),
        ("claude", "2.1.332 (Claude Code)"),
        ("codex", "codex-cli 0.172.0"),
        ("opencode", "2.2.0"),
    ] {
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\n[ \"$#\" = 1 ] && [ \"$1\" = --version ] || exit 55\nprintf '%s\\n' '{version}'\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_ddg-host"));
    sb.configure(daemon.arg("serve"));
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let xdg = home.join("xdg");
    let oc_dir = xdg.join("opencode/plugins/ddg-agent-resume");
    let oc_tui = oc_dir.join("tui.ts");
    daemon
        .env("XDG_CONFIG_HOME", &xdg)
        .env("HOME", &home)
        .env("PATH", path)
        .env("PI_CODING_AGENT_DIR", home.join("pi"))
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"));
    let mut child = daemon.spawn().unwrap();
    struct Stop<'a>(&'a mut std::process::Child);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _stop = Stop(&mut child);
    let socket = sb.run.join("host.sock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut operator = sb.connect();
    let mut relay = sb.connect();
    let _: Value = relay.call("host.relay_attach", json!({})).unwrap();
    for method in [STATUS, INSTALL, UNINSTALL] {
        let denied = relay.call::<Value>(method, json!({})).unwrap_err();
        assert!(format!("{denied:?}").contains("requires an operator connection"));
    }
    let status: ResumeHooksStatusResult = operator.call(STATUS, json!({})).unwrap();
    assert_eq!(status.providers.len(), 5);
    assert!(status.providers.iter().all(|p| p.supports_auto_resume));
    assert_eq!(status.providers[4].state, ResumeHookState::NotInstalled);
    assert_eq!(fs::read_dir(&home).unwrap().count(), 1);

    let policy = sb.state.join("resume_policy.json");
    let before = fs::read(&policy).unwrap();
    let denied: ResumeHooksStatusResult = operator
        .call(
            INSTALL,
            json!({"providers":[],"grant_consent":false,"auto_link_future_detected":true}),
        )
        .unwrap();
    assert!(!denied.auto_link_future_detected);
    assert!(
        denied.providers
            .iter()
            .all(|p| p.reason.as_deref() == Some("hook_consent_required"))
    );
    assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
    assert_eq!(fs::read(&policy).unwrap(), before);
    assert!(!sb.state.join("hooks").exists());

    for (method, params) in [
        (STATUS, json!({})),
        (INSTALL, json!({"providers":[],"grant_consent":true})),
        (UNINSTALL, json!({"providers":[],"revoke_consent":true})),
    ] {
        let mut params = params;
        params["session_token"] = json!("synthetic-token-must-not-echo");
        let error = format!(
            "{:?}",
            sb.connect().call::<Value>(method, params).unwrap_err()
        );
        assert!(
            error.contains("requires an operator connection") && !error.contains("synthetic-token")
        );
    }
    assert!(operator.call::<Value>(STATUS, json!([])).is_err());
    assert!(
        operator
            .call::<Value>(
                INSTALL,
                json!({"providers":["not-a-provider"],"grant_consent":true})
            )
            .is_err()
    );

    let standalone: ResumeHooksStatusResult = operator
        .call(
            INSTALL,
            json!({"providers":["pi", "opencode"],"grant_consent":true}),
        )
        .unwrap();
    assert_eq!(standalone.providers[0].state, ResumeHookState::Installed);
    assert_eq!(standalone.providers[4].state, ResumeHookState::Installed);
    assert!(standalone.providers[4].approved);
    assert_eq!(fs::metadata(&oc_tui).unwrap().permissions().mode() & 0o777, 0o600);
    let oc_plugin = fs::read_to_string(&oc_tui).unwrap();
    assert!(oc_plugin.contains("context.ui.router.current()"));
    let foreign = xdg.join("opencode/plugins/foreign.ts");
    fs::write(&foreign, "foreign plugin").unwrap();
    fs::write(&oc_tui, "edited plugin").unwrap();
    for (method, args) in [
        (STATUS, json!({})),
        (INSTALL, json!({"providers":["opencode"],"grant_consent":true})),
        (UNINSTALL, json!({"providers":["opencode"],"revoke_consent":false})),
    ] {
        let status: ResumeHooksStatusResult = operator.call(method, args).unwrap();
        assert_eq!(status.providers[4].state, ResumeHookState::Conflict);
        assert_eq!(fs::read_to_string(&oc_tui).unwrap(), "edited plugin");
    }
    fs::write(&oc_tui, &oc_plugin).unwrap();
    for name in ["package.json", "tui.js"] {
        let shadow = oc_dir.join(name);
        fs::write(&shadow, "foreign entry").unwrap();
        for (method, args) in [
            (STATUS, json!({})),
            (INSTALL, json!({"providers":["opencode"],"grant_consent":true})),
        ] {
            let status: ResumeHooksStatusResult = operator.call(method, args).unwrap();
            assert_eq!(status.providers[4].state, ResumeHookState::Conflict);
        }
        assert_eq!(fs::read_to_string(&shadow).unwrap(), "foreign entry");
        assert_eq!(fs::read_to_string(&oc_tui).unwrap(), oc_plugin);
        fs::remove_file(shadow).unwrap();
    }
    let oc_removed: ResumeHooksStatusResult = operator
        .call(UNINSTALL, json!({"providers":["opencode"],"revoke_consent":true}))
        .unwrap();
    assert_eq!(oc_removed.providers[4].state, ResumeHookState::NotInstalled);
    assert!(!oc_removed.providers[4].approved && !oc_tui.exists());
    let oc_backup = fs::read_dir(oc_dir).unwrap().next().unwrap().unwrap();
    assert!(oc_backup.file_name().to_string_lossy().ends_with(".bak"));
    assert_eq!(fs::read_to_string(oc_backup.path()).unwrap(), oc_plugin);
    assert_eq!(oc_backup.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&foreign).unwrap(), "foreign plugin");
    assert!(!sb.state.join("hooks").exists());
    assert!(!home.join(".config/opencode").exists());
    let pi_ext = home.join("pi/extensions/ddg-agent-resume.ts");
    let pi_removed: ResumeHooksStatusResult = operator
        .call(UNINSTALL, json!({"providers":["pi"],"revoke_consent":true}))
        .unwrap();
    assert_eq!(pi_removed.providers[0].state, ResumeHookState::NotInstalled);
    assert!(!pi_ext.exists());

    let claude = home.join("claude/settings.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    let user = json!({"env":{"USER_SETTING":"keep me"},"hooks":{"SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"keep me"}]}]}});
    fs::write(&claude, user.to_string()).unwrap();
    let install = json!({"providers":[],"grant_consent":true,"auto_link_future_detected":true});
    let installed: ResumeHooksStatusResult = operator.call(INSTALL, install.clone()).unwrap();
    assert!(
        installed.providers
            .iter()
            .all(|p| p.state == ResumeHookState::Installed && p.approved && p.supports_auto_resume),
        "{installed:?}"
    );
    let helper = sb.state.join("hooks/ddg-resume-hook.sh");
    assert_eq!(
        fs::metadata(&helper).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let ext = fs::read_to_string(&pi_ext).unwrap();
    assert!(ext.contains("session_start") && ext.contains("session_shutdown"));
    let agy: Value =
        serde_json::from_slice(&fs::read(home.join(".gemini/config/hooks.json")).unwrap()).unwrap();
    assert_eq!(
        agy["ddg-agent-resume"]["SessionStart"][0]["type"],
        "command"
    );
    let codex: Value =
        serde_json::from_slice(&fs::read(home.join("codex/hooks.json")).unwrap()).unwrap();
    assert_eq!(
        codex["hooks"]["SessionStart"][0]["hooks"][0]["type"],
        "command"
    );
    let installed_bytes = fs::read(&claude).unwrap();
    let mut edited: Value = serde_json::from_slice(&installed_bytes).unwrap();
    assert_eq!(edited["env"], user["env"]);
    assert_eq!(
        edited["hooks"]["SessionStart"][0],
        user["hooks"]["SessionStart"][0]
    );
    let entries = || {
        fs::read_dir(claude.parent().unwrap())
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    };
    assert_eq!(entries().len(), 2);
    let backup = entries()
        .into_iter()
        .find(|e| e.file_name().to_string_lossy().ends_with(".bak"))
        .unwrap();
    assert_eq!(fs::read_to_string(backup.path()).unwrap(), user.to_string());
    assert_eq!(
        backup.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        operator
            .call::<ResumeHooksStatusResult>(INSTALL, install)
            .unwrap(),
        installed
    );
    assert_eq!(entries().len(), 2);
    assert_eq!(fs::read(&claude).unwrap(), installed_bytes);

    // User changes outside DDG's entry survive; an edited DDG entry is untouchable.
    edited["user_edit"] = json!(true);
    fs::write(&claude, edited.to_string()).unwrap();
    fs::write(&pi_ext, format!("{ext}\n// user edited\n")).unwrap();
    let removed: ResumeHooksStatusResult = operator
        .call(UNINSTALL, json!({"providers":[],"revoke_consent":true}))
        .unwrap();
    assert_eq!(removed.providers[0].state, ResumeHookState::Conflict);
    assert_eq!(removed.providers[4].state, ResumeHookState::NotInstalled);
    assert!(!oc_tui.exists());
    assert!(pi_ext.exists());
    assert!(!helper.exists());
    let rebuilt: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
    assert_eq!(rebuilt["user_edit"], true);
    assert_eq!(rebuilt["hooks"], user["hooks"]);
    assert_eq!(rebuilt["env"], user["env"]);
    let auto: ResumeHooksStatusResult = operator
        .call(
            INSTALL,
            json!({"providers":["codex"], "grant_consent":false}),
        )
        .unwrap();
    assert_eq!(auto.providers[3].state, ResumeHookState::Installed);
    assert!(!auto.providers[3].approved);
    fs::write(
        bin.join("codex"),
        "#!/bin/sh\nprintf 'unrecognized secret version'\n",
    )
    .unwrap();
    let unsupported: ResumeHooksStatusResult = operator
        .call(
            INSTALL,
            json!({"providers":["codex"], "grant_consent":false}),
        )
        .unwrap();
    assert_eq!(
        unsupported.providers[3].reason.as_deref(),
        Some("unsupported_hook_environment")
    );
}
