#![cfg(unix)]

mod common;

// Seed the host-owned approval store explicitly; no approval RPC exists in I4.
#[allow(dead_code)]
#[path = "../src/paths.rs"]
mod paths;
#[allow(dead_code)]
#[path = "../src/plugin_store.rs"]
mod plugin_store;

use common::{HostSandbox, eventually};
use ddg_agents_proto::frame::{Frame, FrameKind, read_frame, write_frame};
use ddg_agents_proto::host::{PluginActionRunResult, PluginStreamEvent, PluginSubscribeResult, TabAttachResult};
use ddg_agents_proto::rpc::ErrorKind;
use ddg_agents_proto::terminal::PtyListResult;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

fn start_action_fixture(sb: &mut HostSandbox) -> u64 {
    let dir = sb.root.join("plugins/actions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.toml"), r#"
name = "actions"
version = "1"
protocol_version = 2
command = ["python3", "./backend.py"]
capabilities = ["ui_badge"]
methods = ["ext.actions.echo", "ext.actions.reverse", "ext.actions.crash"]
[[actions]]
kind = "rpc"
id = "host"
label = "Host"
scope = "host"
method = "ext.actions.echo"
default_params = { approved = true }
[[actions]]
kind = "rpc"
id = "room"
label = "Room"
scope = "room"
method = "ext.actions.echo"
[[actions]]
kind = "rpc"
id = "tab"
label = "Tab"
scope = "tab"
method = "ext.actions.echo"
[[actions]]
kind = "tui"
id = "overlay"
label = "Overlay"
scope = "tab"
mode = "overlay"
argv = ["sh", "./tui.sh"]
[[actions]]
kind = "tui"
id = "visible"
label = "Visible TUI"
scope = "room"
mode = "tab"
argv = ["sh", "./tui.sh"]
"#).unwrap();
    std::fs::write(dir.join("backend.py"), r#"
import json, socket, sys
def send(**message):
    print(json.dumps(dict(jsonrpc="2.0", **message)), flush=True)
for line in sys.stdin:
    r = json.loads(line)
    method, ident = r.get("method"), r["id"]
    if method == "plugin.hello":
        send(id=ident, result=dict(name="actions", version="1", protocol_version=2,
             methods=[dict(name="ext.actions." + name) for name in ("echo", "reverse", "crash")]))
    elif method == "ext.actions.echo":
        params = r["params"]
        if "worktree_boundary_probe" in params:
            probe = params["worktree_boundary_probe"]
            with socket.socket(socket.AF_UNIX) as sock:
                sock.settimeout(5)
                sock.connect(probe["socket"])
                with sock.makefile("rb") as replies:
                    errors = []
                    for ix, (route, args) in enumerate(probe["requests"]):
                        req = dict(jsonrpc="2.0", id=ix, method=route, params=args)
                        sock.sendall((json.dumps(req) + "\n").encode())
                        errors.append(json.loads(replies.readline())["error"]["data"]["kind"])
            send(id=ident, result=errors)
        else:
            send(id=ident, result=params)
    elif method == "ext.actions.reverse":
        send(id=ident+10000, **r["params"])
    elif method == "ext.actions.crash":
        raise SystemExit(1)
    elif not method:
        send(id=ident-10000, **{key: r[key] for key in ("result", "error") if key in r})
"#).unwrap();
    std::fs::write(dir.join("tui.sh"), r#"
if env | grep -Eq '^DDG_(SESSION_ID|ROOM_ID|HOST_ID|SESSION_TOKEN|HOST_SOCK|TERMINAL_SOCK|ADMIN_SOCK)='; then
    echo unexpected-bridge
fi
printf 'PACKAGE:%s\nCONTEXT:%s\n' "$PWD" "$DDG_PLUGIN_CONTEXT_CWD"
exec cat
"#).unwrap();
    std::fs::write(sb.space.join("tui.sh"), "echo wrong-tui\n").unwrap();
    sb.start_core();
    plugin_store::approve_integration_snapshot(&sb.state, &dir);
    sb.start_host();
    let mut ui = sb.connect();
    eventually(|| {
        let info: Value = ui.call("host.plugin_inspect", json!({"name":"actions"})).ok()?;
        (info["plugin"]["status"] == "running").then(|| info["plugin"]["action_rev"].as_u64().unwrap())
    })
}

fn action(rev: u64, id: &str) -> Value {
    json!({"plugin":"actions", "action_id":id, "expected_action_rev":rev})
}

fn scoped_tab(rev: u64, action_id: &str, room_id: &str, tab_id: &str, generation: u64) -> Value {
    let mut p = action(rev, action_id);
    p["scope_room_id"] = json!(room_id);
    p["scope_tab_id"] = json!(tab_id);
    p["expected_tab_gen"] = json!(generation);
    p
}

fn run_tui(ui: &mut common::HostClient, p: Value) -> (String, ddg_agents_proto::host::TabRecord) {
    let reply = ui.call("host.plugin_action_run", p).unwrap();
    let PluginActionRunResult::Tui { room_id, tab, .. } = reply else { panic!("expected TUI") };
    (room_id, *tab)
}

#[test]
fn plugin_backend_direct_peer_cannot_use_worktree_routes() {
    let mut sb = HostSandbox::new("worktree-peer");
    start_action_fixture(&mut sb);
    let mut ui = sb.connect();
    let repo = sb.space.join("repo");
    common::git_repo(&repo);
    let created: ddg_agents_proto::host::RoomCreateResult = ui.call("host.room_create", json!({
        "cols":80,"rows":24,"space_cwd":repo,"executor":common::executor("exec cat"),
    })).unwrap();
    let room = created.room;
    let repo_id = common::eventually(|| ui.catalog().catalog.rooms.into_iter()
        .find(|r| r.id == room.id).unwrap().repo.map(|repo| repo.id));
    let query = json!({"room_id":room.id});
    let scoped = json!({"room_id":room.id,"cols":80,"rows":24,
        "worktree_scope":{"repo_id":repo_id,"worktree_path":repo}});
    let methods = json!([
        ["host.worktree_list", query],
        ["host.tab_create", scoped],
        ["host.session_worktree_list", query],
        ["host.session_create", scoped],
    ]);
    let errors: Vec<ErrorKind> = ui.call("ext.actions.echo", json!({"worktree_boundary_probe": {
        "socket": sb.run.join("host.sock"), "requests": methods,
    }})).unwrap();
    assert_eq!(errors, vec![ErrorKind::PermissionDenied; 4]);
    let rooms = ui.catalog().catalog.rooms;
    assert_eq!(rooms.iter().find(|r| r.id == room.id).unwrap().tabs.len(), 1);
}

#[test]
fn ut05_overlay_singleflight_promote_cas_and_reap_after_host_reboot() {
    let mut sb = HostSandbox::new("i8-overlay");
    let rev = start_action_fixture(&mut sb);
    let mut ui = sb.connect();
    let room = ui.visible().room;
    let tab = &room.tabs[0];
    let p = scoped_tab(rev, "overlay", &room.id, &tab.id, tab.run_generation);
    let barrier = std::sync::Barrier::new(2);
    let (first, second) = std::thread::scope(|scope| {
        let concurrently = || {
            let mut peer = sb.connect();
            barrier.wait();
            run_tui(&mut peer, p.clone())
        };
        let peer = scope.spawn(concurrently);
        (concurrently(), peer.join().unwrap())
    });
    assert_eq!(first, second);
    assert!(first.0.starts_with("rm_bg_"));
    let overlay = first.1;
    assert_eq!(json!(overlay.plugin_origin)["mode"], "overlay");
    let close = |generation| json!({"tab_id":overlay.id,"expected_run_generation":generation});
    let promote = |generation| json!({"tab_id":overlay.id,"target_room_id":room.id,"expected_run_generation":generation});
    assert_eq!(ui.call::<Value>("host.plugin_overlay_close", close(2)).unwrap_err().data.kind, ErrorKind::Conflict);
    assert_eq!(ui.call::<Value>("host.plugin_overlay_promote", promote(2)).unwrap_err().data.kind, ErrorKind::Conflict);
    let promoted: Value = ui.call("host.plugin_overlay_promote", promote(1)).unwrap();
    assert_eq!(promoted["room_id"], room.id);
    assert_eq!(promoted["tab"]["plugin_origin"]["mode"], "tab");
    assert_eq!(promoted["tab"]["pty_id"], json!(overlay.pty_id));
    assert_eq!(ui.call::<Value>("host.plugin_overlay_close", close(1)).unwrap_err().data.kind, ErrorKind::Conflict);
    let (_, reopened) = run_tui(&mut ui, p.clone());
    let _: Value = ui.call("host.plugin_overlay_close", json!({"tab_id":reopened.id,"expected_run_generation":reopened.run_generation})).unwrap();
    let (_, orphan) = run_tui(&mut ui, p);
    assert_ne!(orphan.id, reopened.id);
    assert_ne!(orphan.id, overlay.id);
    let live = |sb: &HostSandbox| sb.terminal().call::<PtyListResult>("pty.list", json!({})).unwrap().ptys;
    assert!(!live(&sb).iter().any(|p| p.session_id == reopened.id));
    assert!(live(&sb).iter().any(|p| p.session_id == orphan.id));
    sb.stop_host();
    assert!(live(&sb).iter().any(|p| p.session_id == orphan.id));
    sb.start_host();
    let ptys = live(&sb);
    assert!(!ptys.iter().any(|p| p.session_id == orphan.id));
    assert!(ptys.iter().any(|p| p.session_id == overlay.id && p.run_generation == 1));
    assert!(ptys.iter().any(|p| p.session_id == tab.id));
    let catalog = sb.connect().catalog().catalog;
    assert!(!catalog.rooms.iter().flat_map(|r| &r.tabs).any(|t| t.id == orphan.id));
}

#[test]
fn ut08_server_action_cas_validates_exact_scope_membership_generation_and_revision() {
    let mut sb = HostSandbox::new("i8-action-cas");
    let rev = start_action_fixture(&mut sb);
    let mut ui = sb.connect();
    let a = ui.visible().room;
    let b = ui.visible().room;
    let id = &a.tabs[0].id;
    let run = |ui: &mut common::HostClient, p| ui.call::<Value>("host.plugin_action_run", p);
    assert_eq!(run(&mut ui, action(rev, "host")).unwrap(), json!({"kind":"rpc","result":{"approved":true}}));
    let mut room = action(rev, "room");
    room["scope_room_id"] = json!(a.id);
    assert!(run(&mut ui, room).is_ok());
    assert!(run(&mut ui, scoped_tab(rev, "tab", &a.id, id, 1)).is_ok());
    for (p, kind) in [
        (action(rev, "room"), ErrorKind::InvalidParams),
        (scoped_tab(rev, "host", &a.id, id, 1), ErrorKind::InvalidParams),
        (scoped_tab(rev, "room", &a.id, id, 1), ErrorKind::InvalidParams),
        (scoped_tab(rev, "overlay", &b.id, id, 1), ErrorKind::NotFound),
        (scoped_tab(rev, "overlay", &a.id, id, 0), ErrorKind::Conflict),
        (scoped_tab(rev + 1, "overlay", &a.id, id, 1), ErrorKind::Conflict),
        (action(rev, "undeclared"), ErrorKind::NotFound),
    ] {
        assert_eq!(run(&mut ui, p).unwrap_err().data.kind, kind);
    }
    let _: Value = ui.call("host.tab_restart", json!({"tab_id":id,"cols":80,"rows":24})).unwrap();
    assert_eq!(run(&mut ui, scoped_tab(rev, "overlay", &a.id, id, 1)).unwrap_err().data.kind, ErrorKind::Conflict);
    assert!(run(&mut ui, scoped_tab(rev, "tab", &a.id, id, 2)).is_ok());
    let hidden = ui.catalog().catalog.rooms.into_iter().filter(|r| r.id.starts_with("rm_bg_")).map(|r| r.tabs.len()).sum::<usize>();
    assert_eq!(hidden, 0, "rejected actions never spawned an overlay");

    let mut tainted = sb.connect();
    let _: Value = tainted.call("ping", json!({"session_token":"invalid"})).unwrap();
    for method in ["host.plugin_action_run", "host.plugin_overlay_close", "host.plugin_overlay_promote", "host.plugin_subscribe", "host.plugin_badges_get"] {
        assert_eq!(tainted.call::<Value>(method, json!({})).unwrap_err().data.kind, ErrorKind::PermissionDenied, "{method}");
    }
    let plain = common::plain_rpc(&sb.run.join("host.sock"), "host.plugin_subscribe", json!({}));
    assert_eq!(plain.error.unwrap().data.kind, ErrorKind::InvalidParams);
    let doc: Value = ui.call("rpc.discover", json!({})).unwrap();
    let methods = doc["methods"].as_array().unwrap();
    for method in ["host.plugin_action_run", "host.plugin_overlay_close", "host.plugin_overlay_promote", "host.plugin_subscribe", "host.plugin_badges_get"] {
        assert!(methods.iter().any(|m| m["name"] == method), "{method}");
    }
    assert!(!methods.iter().any(|m| m["name"].as_str().unwrap().starts_with("admin.")));

    let manifest = sb.root.join("plugins/actions/plugin.toml");
    let replacement = std::fs::read_to_string(&manifest).unwrap().replace("approved = true", "approved = false");
    std::fs::write(manifest, replacement).unwrap();
    let admin = sb.run.join("host-admin.sock");
    let stage = common::plain_rpc(&admin, "admin.plugin_trust_prepare", json!({"name":"actions"})).result.unwrap();
    let commit = common::plain_rpc(&admin, "admin.plugin_trust_commit", json!({
        "stage_id":stage["stage_id"], "expected_tree_sha256":stage["package_tree_sha256"],
        "expected_old_state":stage["old_state"],
    }));
    assert!(commit.error.is_none(), "{commit:?}");
    let current: Value = ui.call("host.plugin_inspect", json!({"name":"actions"})).unwrap();
    let current = current["plugin"]["action_rev"].as_u64().unwrap();
    assert!(current > rev);
    assert_eq!(run(&mut ui, action(rev, "host")).unwrap_err().data.kind, ErrorKind::Conflict);
    assert_eq!(run(&mut ui, action(current, "host")).unwrap(), json!({"kind":"rpc","result":{"approved":false}}));
}

// The pre-plugin client knows the old record, not the new optional origin.
#[derive(serde::Deserialize, serde::Serialize)]
struct LegacyTab {
    id: String,
    run_generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_host_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    space_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    title: String,
    executor: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pty_id: Option<u32>,
    runtime: Value,
}

fn read_plugin_update(ui: &mut common::HostClient, channel: u32) -> PluginStreamEvent {
    let frame = ui.read_where(|f| f.channel == channel);
    assert_eq!(frame.kind, FrameKind::Data);
    let result = serde_json::from_slice(&frame.payload).unwrap();
    ui.send(Frame::credit(channel, frame.payload.len() as u32));
    result
}

#[test]
fn ut06_real_legacy_catalog_and_plugin_stream_are_isolated_with_badge_cleanup_and_readonly_tui() {
    let mut sb = HostSandbox::new("i8-wire");
    let rev = start_action_fixture(&mut sb);
    let mut ui = sb.connect();
    assert!(ui.hello["features"].as_array().unwrap().iter().any(|f| f == "plugins_v1"));
    let room: Value = ui.call("host.room_create", json!({
        "cols":120, "rows":24, "space_cwd":sb.space, "executor":common::executor("exec cat")
    })).unwrap();
    let room = &room["room"];
    let room_id = room["id"].as_str().unwrap();
    let ordinary = &room["tabs"][0];
    let extra_rooms: Vec<_> = (0..5).map(|_| ui.visible().room.id).collect();

    let socket = UnixStream::connect(sb.run.join("host.sock")).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    let mut legacy = BufReader::new(socket);
    legacy.get_mut().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"protocol_version\":1,\"framed\":true}}\n").unwrap();
    let mut hello = String::new();
    legacy.read_line(&mut hello).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&hello).unwrap()["result"]["protocol_version"], 1);
    write_frame(legacy.get_mut(), &Frame::data(0, br#"{"jsonrpc":"2.0","id":2,"method":"host.catalog_subscribe","params":{}}"#.to_vec())).unwrap();
    let old_reply = read_frame(&mut legacy).unwrap().unwrap();
    assert_eq!(old_reply.channel, 0);
    let old: Value = serde_json::from_slice(&old_reply.payload).unwrap();
    let old_channel = old["result"]["channel"].as_u64().unwrap() as u32;
    let ordinary_wire = &old["result"]["catalog"]["rooms"][0]["tabs"][0];
    let old_tab: LegacyTab = serde_json::from_value(ordinary_wire.clone()).unwrap();
    let bytes = serde_json::to_vec(&json!(old_tab)).unwrap();
    assert_eq!(serde_json::to_vec(ordinary_wire).unwrap(), bytes);
    assert_eq!(serde_json::to_vec(ordinary).unwrap(), bytes);
    assert!(old_reply.payload.windows(bytes.len()).any(|b| b == bytes));

    let subscribe: PluginSubscribeResult = ui.call("host.plugin_subscribe", json!({})).unwrap();
    let baseline: Value = sb.connect().call("host.plugin_badges_get", json!({})).unwrap();
    assert_eq!(baseline, json!({"plugins_rev":subscribe.plugins_rev,"badges":subscribe.badges}));
    assert_eq!(subscribe.plugins.len(), 1);
    assert_eq!(subscribe.plugins[0].action_rev, Some(rev));
    assert_eq!(subscribe.plugins[0].status, ddg_agents_proto::plugin::PluginStatus::Running);
    assert!(subscribe.badges.is_empty());

    let mut p = action(rev, "visible");
    p["scope_room_id"] = json!(room_id);
    p["cols"] = json!(120);
    let (_, tui) = run_tui(&mut ui, p);
    let expected = json!(tui);
    let mut old_result = None;
    while old_result.is_none() {
        let f = read_frame(&mut legacy).unwrap().unwrap();
        assert!(f.channel == old_channel || f.channel == 0, "unexpected legacy channel");
        let note: Value = serde_json::from_slice(&f.payload).unwrap();
        let method = note["method"].as_str().unwrap();
        assert!(matches!(method, "host.catalog_changed" | "host.tab_activity_changed"), "{method}");
        old_result = note["params"]["catalog"]["rooms"].as_array().and_then(|rooms| {
            rooms.iter().flat_map(|r| r["tabs"].as_array().unwrap()).find(|t| t["id"] == tui.id).cloned()
        });
    }
    let old_result = old_result.unwrap();
    let decoded: LegacyTab = serde_json::from_value(old_result.clone()).unwrap();
    let mut stripped = old_result.clone();
    assert_eq!(stripped.as_object_mut().unwrap().remove("plugin_origin").unwrap()["mode"], "tab");
    assert_eq!(json!(decoded), stripped);
    for field in ["id", "run_generation", "executor", "space_cwd", "pty_id", "runtime"] {
        assert_eq!(old_result[field], expected[field], "legacy field {field}");
    }

    let screen = |ui: &mut common::HostClient| ui.call::<Value>("host.tab_screen", json!({"tab_id":tui.id,"lines":24,"max_bytes":8192})).unwrap()["text"].as_str().unwrap().to_owned();
    eventually(|| {
        let text = screen(&mut ui);
        assert!(!text.contains("wrong-tui") && !text.contains("unexpected-bridge"), "{text}");
        (text.contains("PACKAGE:") && text.contains(&format!("CONTEXT:{}", sb.space.display()))).then_some(())
    });
    let mut observer = sb.connect();
    let attached: TabAttachResult = observer.call("host.tab_attach", json!({"tab_id":tui.id,"want_control":false,"cols":45,"rows":10})).unwrap();
    assert_eq!(attached.mode, ddg_agents_proto::terminal::ControlMode::Readonly);
    observer.send_input(attached.channel, b"OBSERVER_INPUT\r");
    observer.send(Frame { channel: attached.channel, kind: FrameKind::Resize, payload: [45u16.to_le_bytes(), 10u16.to_le_bytes()].concat() });
    // This request travels on the same terminal connection after input/resize.
    let check: TabAttachResult = observer.call("host.tab_attach", json!({
        "tab_id":tui.id,"want_control":false,"cols":45,"rows":10
    })).unwrap();
    assert_eq!((check.cols, check.rows), (120, 24));
    let controller: TabAttachResult = observer.call("host.tab_attach", json!({
        "tab_id":tui.id,"want_control":true,"cols":120,"rows":24
    })).unwrap();
    assert_eq!(controller.mode, ddg_agents_proto::terminal::ControlMode::Control);
    observer.send_input(controller.channel, b"CONTROL_INPUT\r");
    eventually(|| screen(&mut ui).contains("CONTROL_INPUT").then_some(()));
    let pty = sb.terminal().call::<PtyListResult>("pty.list", json!({})).unwrap().ptys.into_iter()
        .find(|p| p.session_id == tui.id).unwrap();
    assert_eq!((pty.cols, pty.rows), (120, 24));
    assert!(!screen(&mut ui).contains("OBSERVER_INPUT"));

    let set_badge = |ui: &mut common::HostClient, room_id: &str, tab_id: Option<&str>, i| {
        ui.call::<Value>("ext.actions.reverse", json!({"method":"host.plugin_badge_set", "params":{
            "room_id":room_id, "tab_id":tab_id, "key":format!("k{i}"), "icon":"i\u{202e}",
            "label":format!("{}\u{202e}\nmore", "é".repeat(24)), "detail": "d".repeat(125),
        }}))
    };
    set_badge(&mut ui, room_id, Some(&tui.id), 0).unwrap();
    let PluginStreamEvent::Snapshot { plugins_rev, badges, plugins } = read_plugin_update(&mut ui, subscribe.channel);
    assert!(plugins_rev > subscribe.plugins_rev);
    assert_eq!(plugins, subscribe.plugins);
    assert_eq!(badges[0].label, "é".repeat(24));
    assert_eq!(badges[0].detail.as_deref(), Some("d".repeat(120).as_str()));
    assert_eq!(badges[0].icon, "i");
    assert_eq!(badges[0].tab_id.as_deref(), Some(tui.id.as_str()));

    let profile = ddg_agents_transport::HostProfile {
        transport: ddg_agents_transport::HostTransport::Local {
            sock_path: Some(sb.run.join("host.sock").to_str().unwrap().into()),
        },
        ..ddg_agents_transport::HostProfile::local_default()
    };
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        use ddg_agents_transport::{HostClient, StreamError};
        let (old, _events) = HostClient::connect_once(profile.clone(), "i8-old-sub").await.unwrap();
        let mut stale = old.plugin_subscribe().await.unwrap();
        assert!(matches!(&*stale.snapshot().unwrap(), PluginStreamEvent::Snapshot { plugins_rev: r, .. } if *r == plugins_rev));
        old.close();
        let (new, _events) = HostClient::connect_once(profile, "i8-new-sub").await.unwrap();
        let current = new.plugin_subscribe().await.unwrap();
        assert!(current.snapshot().is_some());
        assert!(stale.snapshot().is_none());
        assert_eq!(stale.recv().await, Err(StreamError::Disconnected));
        new.close();
    });

    for i in 1..4 {
        set_badge(&mut ui, room_id, Some(&tui.id), i).unwrap();
    }
    assert_eq!(common::code(set_badge(&mut ui, room_id, Some(&tui.id), 4).unwrap_err()), "plugin_badge_limit");
    let targets = [(room_id, None), (room_id, ordinary["id"].as_str())];
    for (room, tab) in targets.into_iter().chain(extra_rooms.iter().map(|r| (r.as_str(), None))) {
        for i in 0..4 {
            set_badge(&mut ui, room, tab, i).unwrap();
        }
    }
    let ninth = ui.visible().room.id;
    assert_eq!(common::code(set_badge(&mut ui, &ninth, None, 0).unwrap_err()), "plugin_badge_limit");
    let get = |ui: &mut common::HostClient| ui.call::<Value>("host.plugin_badges_get", json!({})).unwrap();
    assert_eq!(get(&mut ui)["badges"].as_array().unwrap().len(), 32);
    let _: Value = ui.call("host.tab_close", json!({"tab_id":tui.id})).unwrap();
    assert_eq!(get(&mut ui)["badges"].as_array().unwrap().len(), 28);

    let drain_to = |ui: &mut common::HostClient, rev| loop {
        let event = read_plugin_update(ui, subscribe.channel);
        let PluginStreamEvent::Snapshot { plugins_rev, .. } = &event;
        if *plugins_rev >= rev { break event; }
    };
    let admin = sb.run.join("host-admin.sock");
    assert!(common::plain_rpc(&admin, "admin.plugin_reload", json!({"name":"actions"})).error.is_none());
    let PluginStreamEvent::Snapshot { badges, plugins, .. } = drain_to(&mut ui, get(&mut sb.connect())["plugins_rev"].as_u64().unwrap());
    assert!(badges.is_empty());
    assert_eq!(plugins[0].status, ddg_agents_proto::plugin::PluginStatus::Running);
    set_badge(&mut ui, room_id, None, 0).unwrap();
    assert_eq!(ui.call::<Value>("ext.actions.crash", json!({})).unwrap_err().data.kind, ErrorKind::PluginUnavailable);
    let cleared = get(&mut ui);
    let PluginStreamEvent::Snapshot { badges, plugins, .. } = drain_to(&mut ui, cleared["plugins_rev"].as_u64().unwrap());
    assert!(badges.is_empty());
    assert_eq!(plugins[0].status, ddg_agents_proto::plugin::PluginStatus::Failed);

    // Legacy subscriber never opted in. Drain all wire traffic since the
    // coexistence check and reject any new method or plugin stream frame.
    legacy.get_mut().set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    loop {
        match read_frame(&mut legacy) {
            Ok(Some(f)) => {
                let note: Value = serde_json::from_slice(&f.payload).unwrap();
                let method = note["method"].as_str().unwrap();
                if f.channel == 0 {
                    assert_eq!(method, "host.tab_control_changed");
                } else {
                    assert_eq!(f.channel, old_channel);
                    assert!(matches!(method, "host.catalog_changed" | "host.tab_activity_changed" | "host.tab_seen_changed"));
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => break,
            other => panic!("unexpected legacy read: {other:?}"),
        }
    }
    let _: Value = ui.call("ping", json!({"session_token":"invalid"})).unwrap();
    loop {
        let f = ui.read_where(|f| f.channel == subscribe.channel);
        if f.kind == FrameKind::Close { break; }
        assert_eq!(f.kind, FrameKind::Data);
    }
}

fn place_demo(sb: &HostSandbox) -> std::path::PathBuf {
    let dir = sb.root.join("plugins/demo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/demo_plugin.py"),
        dir.join("demo_plugin.py"),
    )
    .unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        r#"
name = "demo"
version = "0.1.0"
protocol_version = 2
methods = ["ext.demo.echo", "ext.demo.room_count", "ext.demo.try_forbidden_write", "ext.demo.crash"]
command = ["python3", "./demo_plugin.py"]
capabilities = ["host_read"]
timeout_ms = 5000
"#,
    )
    .unwrap();
    dir
}

#[test]
fn unapproved_demo_is_not_loaded() {
    let mut sb = HostSandbox::new("plugins-unapproved");
    place_demo(&sb);
    sb.start_core();
    sb.start_host();
    let mut c = sb.connect();
    let disc: Value = c.call("rpc.discover", json!({})).unwrap();
    assert!(
        !disc["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "ext.demo.echo")
    );
    let error = c.call::<Value>("ext.demo.echo", json!({})).unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::PluginUnavailable);
}

#[test]
fn plugin_discovery_capability_sandbox_and_crash_isolation() {
    let mut sb = HostSandbox::new("plugins-approved");
    let dir = place_demo(&sb);
    let gate = sb.root.join("demo-reverse");
    let manifest = dir.join("plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace(
        "\"./demo_plugin.py\"",
        &format!("\"./gate.py\", {}", json!(gate)),
    );
    std::fs::write(&manifest, text).unwrap();
    std::fs::write(
        dir.join("gate.py"),
        r#"
import json, pathlib, runpy, sys, time
marker = pathlib.Path(sys.argv[1])
class CheckedInput:
    def readline(self):
        line = sys.__stdin__.readline()
        if line:
            value = json.loads(line)
            assert value.get("method") != "plugin.event"
            if value.get("method") == "plugin.hello":
                assert value["params"]["protocol_version"] == 2
        return line
    def __iter__(self):
        return iter(self.readline, "")
class GateOutput:
    def write(self, line):
        if line.startswith("{") and json.loads(line).get("method") == "host.catalog_get":
            marker.touch()
            while not marker.with_suffix(".release").exists():
                time.sleep(0.005)
        return sys.__stdout__.write(line)
    def flush(self):
        sys.__stdout__.flush()
sys.stdin = CheckedInput()
sys.stdout = GateOutput()
runpy.run_path("demo_plugin.py")
"#).unwrap();
    sb.start_core();
    plugin_store::approve_integration_snapshot(&sb.state, &dir);
    sb.start_host();
    let mut c = sb.connect();

    let disc: Value = eventually(|| {
        let doc: Value = c.call("rpc.discover", json!({})).unwrap();
        doc["methods"].as_array()?.iter().any(|m| m["name"] == "ext.demo.echo").then_some(doc)
    });
    let methods = disc["methods"].as_array().unwrap();
    assert!(methods.iter().any(|m| m["name"] == "host.room_create"));
    assert!(methods.iter().any(|m| m["name"] == "ext.demo.echo"));
    let echo: Value = c
        .call("ext.demo.echo", json!({ "text": "hello plugin" }))
        .unwrap();
    assert_eq!(echo["echo"], "hello plugin");
    let undeclared = c.call::<Value>("ext.demo.undeclared", json!({})).unwrap_err();
    assert_eq!(undeclared.data.kind, ErrorKind::NotFound);
    assert_eq!(undeclared.message, "extension method was not declared");
    let info: Value = c.call("host.plugin_inspect", json!({"name":"demo"})).unwrap();
    assert_eq!(info["plugin"]["status"], "running");

    let mut tainted = sb.connect();
    let _: Value = tainted.call("ping", json!({"session_token": "synthetic-invalid"})).unwrap();
    for method in ["host.plugin_list", "host.plugin_inspect", "ext.demo.echo"] {
        assert_eq!(tainted.call::<Value>(method, json!({"name": "demo"})).unwrap_err().data.kind,
            ErrorKind::PermissionDenied, "{method}");
    }

    let created = c.visible();
    let tab_id = &created.room.tabs[0].id;
    sb.connect().hidden(&sb.get_token(tab_id).0, "exec cat");
    let mut other = sb.connect();
    let count: Value = std::thread::scope(|scope| {
        let sb = &sb;
        let first =
            scope.spawn(move || sb.connect().call("ext.demo.room_count", json!({})).unwrap());
        eventually(|| gate.exists().then_some(()));
        let ping: Value = other.call("ping", json!({})).unwrap();
        assert_eq!(ping["ok"], true);
        std::fs::write(gate.with_extension("release"), "").unwrap();
        first.join().unwrap()
    });
    let echo: Value = c.call("ext.demo.echo", json!({"text":"retried"})).unwrap();
    assert_eq!(echo["echo"], "retried");
    assert_eq!(count["rooms"], 1);
    assert_eq!(count["room_ids"], json!([created.room.id]));

    let denied = c
        .call::<Value>("ext.demo.try_forbidden_write", json!({}))
        .unwrap_err();
    assert_eq!(denied.data.kind, ErrorKind::PermissionDenied);
    let crashed = c.call::<Value>("ext.demo.crash", json!({})).unwrap_err();
    assert_eq!(crashed.data.kind, ErrorKind::PluginUnavailable);
    let ping: Value = c.call("ping", json!({})).unwrap();
    assert_eq!(ping["ok"], true);
    let _: Value = c
        .call("host.tab_close", json!({ "tab_id": tab_id }))
        .unwrap();
}

#[test]
fn ut05_v2_initial_snapshot_and_live_room_tab_events_without_desktop_subscribers() {
    let mut sb = HostSandbox::new("plugin-v2-events");
    let dir = sb.root.join("plugins/event-probe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        r#"
name = "event-probe"
version = "1"
protocol_version = 2
command = ["python3", "./event_probe.py"]
capabilities = ["host_read", "ui_badge"]
methods = ["ext.event-probe.inspect"]
subscriptions = ["room", "tab"]
"#).unwrap();
    std::fs::write(dir.join("event_probe.py"), r#"
import json, sys
def send(**item):
    print(json.dumps(dict(jsonrpc="2.0", **item)), flush=True)
hello = json.loads(sys.stdin.readline())
params = hello["params"]
assert params["protocol_version"] == 2
pending = {}
snapshot = None
notices = []
send(id=99, method="host.plugin_badge_set", params={})
assert json.loads(sys.stdin.readline())["error"]["data"]["kind"] == "unavailable"
send(id=hello["id"], result=dict(name="event-probe", version="1",
    methods=[dict(name="ext.event-probe.inspect")], events=params["subscribed_topics"]))
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("method") == "plugin.event":
        packet = msg["params"]
        notices.append(packet)
        assert packet["instance_gen"] == params["instance_gen"]
        if packet["type"] == "state_resync_required":
            send(id=5000, method="host.visible_state_get", params={})
    elif msg.get("method") == "ext.event-probe.inspect":
        if "reverse" in (msg.get("params") or {}):
            reverse = msg["params"]["reverse"]
            next_id = 5001 + msg["id"]
            pending[next_id] = msg["id"]
            send(id=next_id, **reverse)
        else:
            send(id=msg["id"], result=dict(snapshot=snapshot, notices=notices))
    elif msg["id"] == 5000:
        snapshot = msg["result"]
    else:
        send(id=pending.pop(msg["id"]), **{key: msg[key] for key in ["result", "error"] if key in msg})
"#).unwrap();
    sb.start_core();
    plugin_store::approve_integration_snapshot(&sb.state, &dir);
    sb.start_host();
    let mut operator = sb.connect();
    let first = eventually(|| {
        let info: Value = operator.call("ext.event-probe.inspect", json!({})).ok()?;
        info["snapshot"].is_object().then_some(info)
    });
    assert_eq!(first["notices"][0]["reason"], "initial");
    assert_eq!(
        first["snapshot"]["event_seq"],
        first["notices"][0]["event_seq"]
    );
    assert_eq!(
        first["snapshot"]["instance_gen"],
        first["notices"][0]["instance_gen"]
    );

    let room = operator.visible().room;
    let tab = &room.tabs[0];
    let ready = eventually(|| {
        let info: Value = operator.call("ext.event-probe.inspect", json!({})).unwrap();
        (info["notices"].as_array()?.len() >= 3).then_some(info)
    });
    let events = ready["notices"].as_array().unwrap();
    assert_eq!(events[1]["type"], "room_changed");
    assert_eq!(events[2]["type"], "tab_changed");
    assert_eq!(
        events[2]["host_id"],
        first["snapshot"]["catalog"]["host_id"]
    );
    assert_eq!(events[2]["room_id"], room.id);
    assert_eq!(events[2]["tab_id"], tab.id);
    assert_eq!(events[2]["run_generation"], tab.run_generation);
    assert!(events[1]["event_seq"].as_u64() < events[2]["event_seq"].as_u64());

    let badge: Value = operator.call("ext.event-probe.inspect", json!({"reverse":{
        "method":"host.plugin_badge_set",
        "params":{"room_id":room.id,"tab_id":tab.id,"key":"status","icon":"info","label":"ready"}
    }})).unwrap();
    assert_eq!(badge, json!({"ok":true}));
    let clear: Value = operator.call("ext.event-probe.inspect", json!({"reverse":{
        "method":"host.plugin_badge_clear","params":{"room_id":room.id,"tab_id":tab.id,"key":"status"}
    }})).unwrap();
    assert_eq!(clear, json!({"ok":true}));
    let live: Value = operator
        .call(
            "ext.event-probe.inspect",
            json!({"reverse":{
                "method":"host.visible_state_get","params":{}
            }}),
        )
        .unwrap();
    assert_eq!(live["catalog"]["rooms"][0]["id"], room.id);
    assert_eq!(live["activities"][0]["run_generation"], tab.run_generation);
    assert!(live["activities"][0]["state"].is_null());
}

#[test]
fn admin_upload_is_bounded_and_helper_never_boots_or_forwards_to_a_mismatched_host() {
    use ddg_agents_proto::rpc::{Request, Response};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    let mut sb = HostSandbox::new("plugin-admin");
    let missing = sb.root.join("missing");
    let helper = |sb: &HostSandbox, op: &str, pin: &str, params: Value, absent: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ddg-host"));
        sb.configure(cmd.args(["plugin-admin", op, "--expected-host-id", pin]));
        if absent {
            cmd.env("DDG_STATE_DIR", &missing).env("DDG_RUN_DIR", &missing);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        // Stopped or disallowed helpers may exit without reading stdin.
        let _ = writeln!(child.stdin.take().unwrap(), "{params}");
        child.wait_with_output().unwrap()
    };
    let params = json!({"name":"demo"});
    let stopped = helper(&sb, "inspect-readonly", "expected", params.clone(), true);
    assert!(!stopped.status.success());
    assert!(String::from_utf8_lossy(&stopped.stderr).contains("host_not_running"));
    assert!(!missing.exists());
    let dir = place_demo(&sb);
    sb.start_core();
    let snapshot = plugin_store::approve_integration_snapshot(&sb.state, &dir);
    sb.start_host();
    let mut client = sb.connect();
    let host_id = client.hello["host_id"].as_str().unwrap().to_string();
    let socket = sb.run.join("host-admin.sock");
    let before = eventually(|| {
        common::plain_rpc(&socket, "admin.plugin_inspect_readonly", params.clone()).result
    });
    let wrong = helper(&sb, "revoke", "wrong-host", params.clone(), false);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("host_id_mismatch"));
    for op in ["link-prepare", "link-commit", "unlink"] {
        let got = helper(&sb, op, &host_id, params.clone(), false);
        assert!(!got.status.success());
        assert!(String::from_utf8_lossy(&got.stderr).contains("invalid_params"));
    }
    let ok = helper(&sb, "inspect-readonly", &host_id, params, false);
    assert!(ok.status.success(), "{:?}", ok.stderr);
    let info: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(info["host_id"], host_id);
    assert_eq!(info["old_state"]["kind"], "present");
    assert_eq!(info["old_state"], before["old_state"]);
    assert_ne!(info["plugin"]["status"], "revoked");

    let asset = sb.root.join("fixture.tar.gz");
    assert!(Command::new("tar").env("COPYFILE_DISABLE", "1").args(["--format=ustar", "-czf"])
        .arg(&asset).arg("-C").arg(&dir).args(["plugin.toml", "demo_plugin.py"])
        .status().unwrap().success());
    let bytes = std::fs::read(&asset).unwrap();
    let upload = json!({
        "expected_host_id":host_id,
        "expected_release_meta":{"repo":"synthetic/fixture","release_id":1,"tag":"v1","plugin_name":"demo","version":"0.1.0"},
        "expected_asset_sha256": plugin_store::sha256(&bytes),
        "expected_tree_sha256": snapshot.file_name().unwrap().to_str(),
        "expected_old_state":info["old_state"],
        "asset_name":"fixture.tar.gz",
        "asset_size":bytes.len()
    });
    let staging = sb.state.join("plugins/staging");
    let connect = || {
        let stream = UnixStream::connect(&socket).unwrap();
        stream.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
        stream
    };
    let mut slow = connect();
    let mut oversized = upload.clone();
    oversized["asset_size"] = json!(64 * 1024 * 1024 + 1);
    let denied = common::plain_rpc(&socket, "admin.plugin_release_install", oversized);
    assert_eq!(denied.error.unwrap().data.code.as_deref(), Some("invalid_params"));
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);

    writeln!(slow, "{}", json!(Request::new(1, "admin.plugin_release_install", upload.clone()))).unwrap();
    slow.write_all(&bytes[..1]).unwrap();
    eventually(|| (std::fs::read_dir(&staging).ok()?.count() == 1).then_some(()));
    let inspect = common::plain_rpc(&socket, "admin.plugin_inspect_readonly", json!({"name":"demo"}));
    assert_eq!(inspect.result.unwrap()["old_state"], info["old_state"]);
    let _: Value = client.call("ping", json!({})).unwrap();
    slow.shutdown(std::net::Shutdown::Write).unwrap();
    let mut line = String::new();
    BufReader::new(slow).read_line(&mut line).unwrap();
    let rejected: Response = serde_json::from_str(&line).unwrap();
    assert!(rejected.error.unwrap().message.contains("truncated"));
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);

    let hold = || {
        let mut stream = connect();
        writeln!(stream, "{}", json!(Request::new(1, "admin.plugin_release_install", upload.clone()))).unwrap();
        stream
    };
    let waiting = (0..8).map(|_| hold()).collect::<Vec<_>>();
    eventually(|| (std::fs::read_dir(&staging).ok()?.count() == 8).then_some(()));
    let mut rejected = connect();
    let _ = writeln!(rejected, "{}", json!(Request::new(1, "admin.plugin_inspect_readonly", json!({"name":"demo"}))));
    let mut line = String::new();
    match BufReader::new(rejected).read_line(&mut line) {
        Ok(n) => assert_eq!(n, 0),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset),
    }
    drop(waiting);
    eventually(|| (std::fs::read_dir(&staging).ok()?.count() == 0).then_some(()));

    let mut full = connect();
    writeln!(full, "{}", json!(Request::new(2, "admin.plugin_release_install", upload.clone()))).unwrap();
    full.write_all(&bytes).unwrap();
    let mut line = String::new();
    BufReader::new(full).read_line(&mut line).unwrap();
    let accepted: Response = serde_json::from_str(&line).unwrap();
    assert_eq!(accepted.result, Some(json!({"ok":true})), "{:?}", accepted.error);
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    let inspected = common::plain_rpc(&socket, "admin.plugin_inspect_readonly", json!({"name":"demo"}));
    assert_eq!(inspected.result.unwrap()["plugin"]["source"]["kind"], "release");

    let journal = sb.state.join("plugins/trust.json");
    let approved = std::fs::read(&journal).unwrap();
    let manifest = dir.join("plugin.toml");
    let modern = std::fs::read_to_string(&manifest).unwrap();
    for protocol in ["", "protocol_version = 1"] {
        std::fs::write(&manifest, modern.replace("protocol_version = 2", protocol)).unwrap();
        assert!(Command::new("tar").env("COPYFILE_DISABLE", "1").args(["--format=ustar", "-czf"])
            .arg(&asset).arg("-C").arg(&dir).args(["plugin.toml", "demo_plugin.py"])
            .status().unwrap().success());
        let bytes = std::fs::read(&asset).unwrap();
        let mut legacy = upload.clone();
        legacy["expected_asset_sha256"] = json!(plugin_store::sha256(&bytes));
        legacy["asset_size"] = json!(bytes.len());
        let mut stream = connect();
        writeln!(stream, "{}", json!(Request::new(3, "admin.plugin_release_install", legacy))).unwrap();
        stream.write_all(&bytes).unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let rejected: Response = serde_json::from_str(&line).unwrap();
        assert_eq!(rejected.error.unwrap().data.code.as_deref(), Some("unsupported_plugin_protocol"));
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
        assert_eq!(std::fs::read(&journal).unwrap(), approved);
    }
}

#[test]
fn slow_approved_hellos_start_in_parallel_without_blocking_the_host() {
    let mut sb = HostSandbox::new("plugin-startup");
    sb.start_core();
    let markers = ["slow_a", "slow_b"].map(|name| {
        let dir = sb.root.join("plugins").join(name);
        let marker = sb.root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.json"), json!({
            "name": name, "version":"1", "protocol_version":2, "command":["python3","./slow.py", marker]
        }).to_string()).unwrap();
        std::fs::write(dir.join("slow.py"), r#"
import pathlib, sys, time
sys.stdin.readline()
pathlib.Path(sys.argv[1]).touch()
time.sleep(30)
"#).unwrap();
        plugin_store::approve_integration_snapshot(&sb.state, &dir);
        marker
    });
    let demo = place_demo(&sb);
    plugin_store::approve_integration_snapshot(&sb.state, &demo);
    let start = std::time::Instant::now();
    sb.start_host();
    let mut client = sb.connect();
    eventually(|| {
        let doc: Value = client.call("rpc.discover", json!({})).unwrap();
        (markers.iter().all(|m| m.exists())
            && doc["methods"].as_array()?.iter().any(|m| m["name"] == "ext.demo.echo")).then_some(())
    });
    let ping: Value = client.call("ping", json!({})).unwrap();
    assert_eq!(ping["ok"], true);
    let tab = client.visible().room.tabs.remove(0);
    assert!(tab.pty_id.is_some());
    assert!(start.elapsed() < std::time::Duration::from_secs(5),
        "two stalled hellos serialized startup or delayed unrelated PTYs");
}
