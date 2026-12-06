#![cfg(unix)]

mod common;

// Seed the host-owned approval store explicitly; no approval RPC exists in I4.
#[allow(dead_code)]
#[path = "../src/paths.rs"]
mod paths;
#[allow(dead_code)]
#[path = "../src/plugin_store.rs"]
mod plugin_store;

use common::{HostSandbox, code, eventually, executor, plain_rpc};
use ddg_agents_proto::frame::{Frame, FrameKind};
use ddg_agents_proto::host::RelayFrame;
use ddg_agents_proto::rpc::ErrorKind;
use ddg_agents_proto::terminal::CloseReason;
use ddg_agents_transport::{HostProfile, HostTransport, HostsConfig};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::{
    fs::PermissionsExt,
    net::{UnixListener, UnixStream},
};
use std::process::Command;
use std::time::Duration;

#[test]
fn pinning_tokens_hidden_pty_and_audit_boundaries_are_enforced() {
    let mut sb = HostSandbox::new("relay-sec");
    let trap_path = sb.run.join("never-dial.sock");
    let trap = UnixListener::bind(&trap_path).unwrap();
    trap.set_nonblocking(true).unwrap();
    sb.start_core();
    let self_id = sb.terminal().hello["server_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let profiles = [
        ("unpinned", None),
        ("empty", Some(String::new())),
        ("blank", Some(" \t ".into())),
        ("self", Some(self_id)),
    ];
    let config = HostsConfig {
        hosts: std::iter::once(HostProfile::local_default())
            .chain(profiles.into_iter().map(|(id, pin)| HostProfile {
                id: id.into(),
                label: id.into(),
                expected_host_id: pin,
                transport: HostTransport::Local {
                    sock_path: Some(trap_path.to_str().unwrap().into()),
                },
            }))
            .collect(),
        ..HostsConfig::default()
    };
    config.save(&sb.config.join("hosts.json")).unwrap();
    install_plugin(&sb);
    sb.start_hub();
    let mut admin = sb.connect();
    let a = admin.visible().room.tabs[0].id.clone();
    let token = sb.get_token(&a).0;
    let hidden = admin.hidden(&token, "exec cat");
    let b = hidden.session.session_id;
    let runtime = json!(hidden.session.runtime);
    let error = admin
        .call::<Value>(
            "host.session_list",
            json!({"session_token":token.replacen(&a, &b, 1)}),
        )
        .unwrap_err();
    assert_eq!(code(error), "token_invalid");
    for id in ["unpinned", "empty", "blank", "self"] {
        eventually(|| {
            let error = admin
                .call::<Value>(
                    "host.session_list",
                    json!({"session_token":token,"host_id":id}),
                )
                .unwrap_err();
            (error.data.code.as_deref() == Some("host_security_blocked")).then_some(())
        });
    }
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(
        code(
            sb.connect()
                .call::<Value>("host.relay_attach", json!({}))
                .unwrap_err()
        ),
        "permission_denied"
    );
    for method in [
        "host.session_create",
        "host.session_close",
        "host.session_move",
        "host.session_restart",
        "host.session_write",
        "host.msg_send",
    ] {
        assert_eq!(
            code(
                admin
                    .call::<Value>(method, json!({"session_token":token,"host_id":" ALL "}))
                    .unwrap_err()
            ),
            "invalid_params"
        );
    }

    let mut operator = sb.connect();
    wait_for_boundary(&mut operator);
    let denied = operator
        .call::<Value>(
            "ext.boundary.reverse",
            json!({"method":"pty.kill","params":{"pty_id":runtime["pty_id"]}}),
        )
        .unwrap_err();
    let missing = operator
        .call::<Value>(
            "ext.boundary.reverse",
            json!({"method":"pty.kill","params":{"pty_id":u32::MAX}}),
        )
        .unwrap_err();
    assert_eq!(denied.data.kind, ErrorKind::NotFound);
    assert_eq!(json!(denied), json!(missing));
    let denied_badge = operator
        .call::<Value>(
            "ext.boundary.reverse",
            json!({
                "method":"host.plugin_badge_set",
                "params":{"room_id":"missing","key":"test","icon":"info","label":"test"}
            }),
        )
        .unwrap_err();
    assert_eq!(denied_badge.data.kind, ErrorKind::PermissionDenied);
    let list: Value = operator
        .call("ext.boundary.reverse", json!({"method":"pty.list"}))
        .unwrap();
    assert_eq!(list["ptys"].as_array().unwrap().len(), 1);
    assert_eq!(list["ptys"][0]["session_id"], a);
    let secret = "c2VjcmV0LWJvZHk=";
    let _: Value = admin
        .call(
            "host.msg_send",
            json!({"session_token":token,"to_session_id":b,"data_b64":secret}),
        )
        .unwrap();
    let log = sb.state.join("host.log");
    assert_eq!(
        fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let audit = fs::read_to_string(log).unwrap();
    assert!(audit.contains("msg_send") && !audit.contains(&token) && !audit.contains(secret));
}

#[test]
fn default_remote_rejects_bad_relay_frames_and_revokes_token_bearing_links() {
    let mut sb = HostSandbox::new("relay-rpc");
    sb.start_host();
    let sock = sb.run.join("host.sock");
    let mut plain = BufReader::new(UnixStream::connect(&sock).unwrap());
    plain
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    writeln!(
        plain.get_mut(),
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"host.relay_attach","params":{}})
    )
    .unwrap();
    let mut line = String::new();
    plain.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["error"]["data"]["code"],
        "invalid_params"
    );

    let mut client = sb.connect();
    let attached: Value = client.call("host.relay_attach", json!({})).unwrap();
    let ch = attached["channel"].as_u64().unwrap() as u32;
    for (hop, method, expected) in [
        (2, "host.session_list", "invalid_params"),
        (1, "host.relay_exec", "permission_denied"),
        (1, "host.msg_recv", "permission_denied"),
        (1, "host.session_worktree_list", "permission_denied"),
        (1, "host.session_worktree_create", "permission_denied"),
        (1, "host.session_worktree_remove", "permission_denied"),
        (1, "host.session_create", "permission_denied"),
    ] {
        let params = if method == "host.session_create" {
            json!({"from_session_id":"ses_00000000000000000000000001","room_id":"rm_remote",
                "worktree_scope":{"repo_id":"repo_0000000000000000","worktree_path":"/tmp"}})
        } else {
            json!({})
        };
        let wire = json!({"type":"request", "hop":hop, "request_id":"a", "method":method, "from_host_id":"hub", "params":params});
        client.send(Frame::data(ch, format!("{wire}\n").into_bytes()));
        let data = client.read_where(|f| f.channel == ch && f.kind == FrameKind::Data);
        client.send(Frame::credit(ch, data.payload.len() as u32));
        let RelayFrame::Error { request_id, error } =
            serde_json::from_slice(&data.payload).unwrap()
        else {
            panic!("expected a relay error")
        };
        assert_eq!(request_id, "a");
        assert_eq!(code(error), expected, "{method}");
    }
    let err = client
        .call::<Value>("host.relay_exec", json!({}))
        .unwrap_err();
    assert_eq!(err.data.kind, ErrorKind::NotFound);
    assert_eq!(
        code(
            client
                .call::<Value>("host.session_list", json!({"session_token":"invalid"}))
                .unwrap_err()
        ),
        "token_invalid"
    );
    let closed = client.read_where(|f| f.channel == ch && f.kind == FrameKind::Close);
    assert_eq!(
        serde_json::from_slice::<CloseReason>(&closed.payload).unwrap(),
        CloseReason::Detached
    );
    assert_eq!(
        code(
            client
                .call::<Value>("host.relay_attach", json!({}))
                .unwrap_err()
        ),
        "permission_denied"
    );
    assert_eq!(
        code(
            sb.connect()
                .call::<Value>("host.relay_attach", json!({"session_token":null}))
                .unwrap_err()
        ),
        "permission_denied"
    );
}

#[test]
fn worktree_bridge_rejects_invalid_revoked_background_plugin_and_operator_requests() {
    let mut sb = HostSandbox::new("worktree-sec");
    sb.start_core();
    install_plugin(&sb);
    sb.start_hub();
    let mut operator = sb.connect();
    wait_for_boundary(&mut operator);
    let visible = operator.visible().room;
    let token = sb.get_token(&visible.tabs[0].id).0;
    let mut bridge = sb.connect();
    for method in ["host.room_attach_repo", "host.room_detach_repo",
        "host.session_room_attach_repo", "host.session_room_detach_repo"] {
        let err = bridge.call::<Value>(method, json!({"session_token":token,"room_id":visible.id,
            "path":sb.space,"repo_id":"repo_0000000000000000"})).unwrap_err();
        assert_eq!(err.data.kind, ddg_agents_proto::rpc::ErrorKind::NotFound);
        assert!(err.message.contains("unknown method"), "{method}: {err:?}");
    }
    let hidden = bridge.hidden(&token, "exec cat");
    for (session_method, operator_method, args) in [
        (
            "host.session_worktree_list",
            "host.worktree_list",
            json!({}),
        ),
        (
            "host.session_worktree_create",
            "host.worktree_create",
            json!({
            "path":sb.space,"repo_id":"repo_0000000000000000","branch_mode":{"kind":"detached","target":"HEAD"}}),
        ),
        (
            "host.session_worktree_remove",
            "host.worktree_remove",
            json!({
            "worktree_path":sb.space,"repo_id":"repo_0000000000000000"}),
        ),
    ] {
        let mut params = args;
        params["room_id"] = json!(visible.id);
        assert_eq!(
            code(
                bridge
                    .call::<Value>(session_method, params.clone())
                    .unwrap_err()
            ),
            "token_invalid"
        );
        assert_eq!(
            code(
                bridge
                    .call::<Value>(operator_method, params.clone())
                    .unwrap_err()
            ),
            "permission_denied"
        );
        for method in [session_method, operator_method] {
            let err = operator
                .call::<Value>(
                    "ext.boundary.reverse",
                    json!({"method":method,"params":params}),
                )
                .unwrap_err();
            assert_eq!(code(err), "permission_denied");
        }
        params["session_token"] = json!(token);
        params["host_id"] = json!("another-machine");
        assert_eq!(
            code(
                bridge
                    .call::<Value>(session_method, params.clone())
                    .unwrap_err()
            ),
            "invalid_params"
        );
        params.as_object_mut().unwrap().remove("host_id");
        params["room_id"] = json!(hidden.session.room_id);
        assert_eq!(
            code(bridge.call::<Value>(session_method, params).unwrap_err()),
            "permission_denied"
        );
    }
    let scoped_tab = json!({"room_id":visible.id,"cols":80,"rows":24,
        "worktree_scope":{"repo_id":"repo_0000000000000000","worktree_path":sb.space}});
    let denied = operator
        .call::<Value>(
            "ext.boundary.reverse",
            json!({"method":"host.tab_create","params":scoped_tab}),
        )
        .unwrap_err();
    assert_eq!(code(denied), "permission_denied");
    let denied = bridge
        .call::<Value>("host.tab_create", scoped_tab)
        .unwrap_err();
    assert_eq!(code(denied), "permission_denied");
    let mut scope = json!({"session_token":token,"room_id":visible.id,"host_id":"another-machine",
        "worktree_scope":{"repo_id":"repo_0000000000000000","worktree_path":sb.space}});
    assert_eq!(
        code(
            bridge
                .call::<Value>("host.session_create", scope.clone())
                .unwrap_err()
        ),
        "permission_denied"
    );
    scope.as_object_mut().unwrap().remove("host_id");
    scope["room_id"] = json!(hidden.session.room_id);
    assert_eq!(
        code(
            bridge
                .call::<Value>("host.session_create", scope)
                .unwrap_err()
        ),
        "permission_denied"
    );
    let _: Value = operator
        .call(
            "host.tab_restart",
            json!({"tab_id":visible.tabs[0].id,"cols":80,"rows":24}),
        )
        .unwrap();
    let stale = bridge
        .call::<Value>(
            "host.session_worktree_list",
            json!({"room_id":visible.id,"session_token":token}),
        )
        .unwrap_err();
    assert_eq!(stale.data.code.as_deref(), Some("token_revoked"));
    assert!(!json!(stale).to_string().contains(&token));
    assert!(
        operator
            .catalog()
            .catalog
            .rooms
            .iter()
            .all(|room| room.repo.is_none())
    );
}

#[test]
fn cli_errors_never_echo_token_arguments_and_require_environment() {
    let sb = HostSandbox::new("cli-sec");
    let run = |args: &[&str], token: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ddg-host"));
        cmd.args(args)
            .env_remove("DDG_SESSION_TOKEN")
            .env_remove("DDG_HOST_SOCK")
            .env("DDG_STATE_DIR", &sb.state)
            .env("DDG_RUN_DIR", &sb.run)
            .env("DDG_CONFIG_DIR", &sb.config);
        if let Some(token) = token {
            cmd.env("DDG_SESSION_TOKEN", token);
        }
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        String::from_utf8(output.stderr).unwrap()
    };
    let err = run(&["host", "list", "--token=SECRET"], None);
    assert!(err.contains("invalid_params") && !err.contains("SECRET"));
    for (token, name) in [
        (None, "DDG_SESSION_TOKEN"),
        (Some("SECRET"), "DDG_HOST_SOCK"),
    ] {
        let err = run(&["host", "list"], token);
        assert!(err.contains("missing_env") && err.contains(name) && !err.contains("SECRET"));
    }
}

#[test]
fn update_admin_is_private_and_rejects_known_child_pids() {
    let mut sb = HostSandbox::new("admin-sec");
    sb.start_core();
    install_plugin(&sb);
    sb.start_host();
    let path = sb.run.join("host-admin.sock");
    assert_eq!(
        fs::metadata(&sb.run).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut client = sb.connect();
    let session = client.visible().room.tabs[0].id.clone();
    let token = sb.get_token(&session).0;
    for name in [
        "prepare_reload",
        "abort_reload",
        "execute_reload",
        "update.apply",
        "host.update",
        "host.reload",
    ] {
        assert!(
            client.call::<Value>(name, json!({})).is_err(),
            "public socket accepted {name}"
        );
    }
    wait_for_boundary(&mut client);
    let public_plugin_methods = [
        "host.plugin_list",
        "host.plugin_badges_get",
        "host.plugin_subscribe",
        "host.plugin_action_run",
        "host.plugin_overlay_close",
        "host.plugin_overlay_promote",
        "host.resume_hooks_status",
        "host.resume_hooks_install",
        "host.resume_hooks_uninstall",
    ];
    for (method, socket) in [
        ("prepare_reload", path.clone()),
        ("admin.plugin_inspect_readonly", path.clone()),
    ].into_iter().chain(public_plugin_methods.map(|method| (method, sb.run.join("host.sock")))) {
        let plugin: Value = client
            .call("ext.boundary.admin", json!({"path":socket, "method":method}))
            .unwrap();
        assert_eq!(plugin["error"]["data"]["code"], "permission_denied", "{method}");
    }
    let allowed = plain_rpc(&path, "admin.plugin_inspect_readonly", json!({"name":"boundary"}));
    assert_eq!(allowed.result.unwrap()["plugin"]["status"], "running");
    assert_eq!(client.call::<Value>("admin.plugin_inspect_readonly", json!({"name":"boundary"}))
        .unwrap_err().data.kind, ErrorKind::NotFound);
    let error = client.call::<Value>("ext.boundary.reverse",
        json!({"method":"admin.plugin_revoke","params":{"name":"boundary"}})).unwrap_err();
    assert_eq!(code(error), "permission_denied");
    let script = sb.root.join("pty-admin.py");
    fs::write(
        &script,
        format!(
            r#"
import json, socket, time
for path, method in [({}, "prepare_reload"), ({}, "admin.plugin_inspect_readonly")] + [({}, m) for m in {}]:
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(path)
        s.sendall((json.dumps({{"jsonrpc":"2.0","id":1,"method":method,"params":{{"name":"boundary"}}}}) + "\n").encode())
        code = json.loads(s.makefile().readline())["error"]["data"]["code"]
        print(method + ":" + code, flush=True)
time.sleep(30)
"#,
            json!(path), json!(path), json!(sb.run.join("host.sock")), json!(public_plugin_methods)
        ),
    )
    .unwrap();
    let pty: Value = client.call("host.room_create", json!({"cols":80, "rows":24,"executor":executor(&format!("exec python3 {}", script.display()))})).unwrap();
    let id = &pty["room"]["tabs"][0]["id"];
    eventually(|| {
        let screen: Value = sb
            .terminal()
            .call(
                "session.read_screen",
                json!({"session_id": id, "lines":24,"max_bytes":8192}),
            )
            .ok()?;
        let text = screen["text"].as_str()?;
        ["prepare_reload", "admin.plugin_inspect_readonly"]
            .into_iter().chain(public_plugin_methods).all(|m| text.contains(&format!("{m}:permission_denied"))).then_some(())
    });
    for method in [
        "prepare_reload",
        "token_snapshot",
        "abort_reload",
        "execute_reload",
    ] {
        let response = plain_rpc(&path, method, json!({}));
        let wire = json!(response).to_string();
        assert!(!wire.contains(&token) && !wire.contains("revoked") && !wire.contains("active"));
        if ["prepare_reload", "abort_reload"].contains(&method) {
            assert_eq!(response.result.unwrap(), json!({"ok":true}));
        } else {
            assert!(response.error.is_some());
        }
    }
    let mismatch = plain_rpc(
        &sb.run.join("host.sock"),
        "hello",
        json!({"framed":false,"protocol_version":999}),
    )
    .error
    .unwrap();
    assert_eq!(mismatch.data.code.as_deref(), Some("protocol_incompatible"));
    let hint: Value = serde_json::from_str(mismatch.data.hint.as_deref().unwrap()).unwrap();
    assert_eq!(
        hint["remote_protocol"],
        ddg_agents_proto::terminal::PROTOCOL_VERSION
    );
    assert_eq!(hint["remote_version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn version_does_not_touch_runtime() {
    let sandbox = HostSandbox::new("version");
    let host = std::path::Path::new(env!("CARGO_BIN_EXE_ddg-host"));
    for bin in [host.to_owned(), host.with_file_name("ddg-terminal-server")] {
        let runtime = sandbox.root.join("must-not-be-created");
        let output = Command::new(&bin)
            .arg("--version")
            .env("DDG_STATE_DIR", &runtime)
            .env("DDG_RUN_DIR", &runtime)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "{} {}\n",
                bin.file_name().unwrap().to_str().unwrap(),
                env!("CARGO_PKG_VERSION")
            )
        );
        assert!(!runtime.exists());
    }
    let restore = Command::new(host)
        .args(["serve", "--restore-tokens-pipe"])
        .env("DDG_RUN_DIR", sandbox.root.join("invalid-restore"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(!restore.status.success());
    assert!(restore.stdout.is_empty());
    assert!(!sandbox.root.join("invalid-restore").exists());
}

fn wait_for_boundary(client: &mut common::HostClient) {
    eventually(|| {
        let doc: Value = client.call("rpc.discover", json!({})).unwrap();
        doc["methods"].as_array()?.iter().any(|m| m["name"] == "ext.boundary.reverse").then_some(())
    });
}

fn install_plugin(sb: &HostSandbox) {
    let dir = sb.root.join("plugins/boundary");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        r#"
name = "boundary"
version = "0.1.0"
protocol_version = 2
methods = ["ext.boundary.reverse", "ext.boundary.admin"]
command = ["python3", "./boundary.py"]
capabilities = ["host_write", "pty_observe", "pty_control"]
"#,
    )
    .unwrap();
    fs::write(
        dir.join("boundary.py"),
        r#"
import json, socket, sys

def send(record):
    print(json.dumps(record), flush=True)

for line in sys.stdin:
    call = json.loads(line)
    if call["method"] == "plugin.hello":
        result = {"result": {"name": "boundary", "version": "0.1.0", "methods": [
            {"name": "ext.boundary.reverse", "description": "Test reverse RPC"},
            {"name": "ext.boundary.admin", "description": "Test admin boundary"}], "events": []}}
    elif call["method"] == "ext.boundary.admin":
        with socket.socket(socket.AF_UNIX) as sock:
            sock.connect(call["params"]["path"])
            sock.sendall((json.dumps({"jsonrpc":"2.0","id":1,"method":call["params"]["method"],"params":{"name":"boundary"}}) + "\n").encode())
            result = {"result": json.loads(sock.makefile().readline())}
    else:
        send({"jsonrpc": "2.0", "id": 99, **call["params"]})
        result = json.loads(sys.stdin.readline())
    send({**result, "jsonrpc": "2.0", "id": call["id"]})
"#,
    )
    .unwrap();
    plugin_store::approve_integration_snapshot(&sb.state, &dir);
}
