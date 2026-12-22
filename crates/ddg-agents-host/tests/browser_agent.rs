#![cfg(unix)]

mod common;

use common::{HostSandbox, code, eventually, executor};
use ddg_agents_proto::host::{TabCreateResult, TabRecord};
use ddg_attachment_validate::{Format, validate_bytes};
use serde_json::{Value, json};

fn session(sandbox: &HostSandbox, profile: Option<&str>) -> (TabRecord, String) {
    let result: TabCreateResult = sandbox
        .connect()
        .call(
            "host.tab_create",
            json!({
                "executor": executor("exec cat"), "agent_profile": profile,
                "space_cwd": sandbox.space, "cols": 80, "rows": 24,
            }),
        )
        .unwrap();
    let (token, _) = sandbox.get_token(&result.tab.id);
    (result.tab, token)
}

#[test]
fn browser_view_rpc_fails_closed_without_native_and_cannot_be_used_as_an_annotation_sender() {
    let mut sandbox = HostSandbox::new("view-controls");
    sandbox.start_host();
    let (own, token) = session(&sandbox, Some("test-agent"));
    let (other, _) = session(&sandbox, Some("test-agent"));
    let mut client = sandbox.connect();
    let features = client.hello["features"].as_array().unwrap();
    assert!(features.iter().any(|f| f == "view_control_v1"));
    assert!(!features.iter().any(|f| f == "browser_annotation_send_v1"));
    assert!(features.iter().any(|f| f == "browser_live_annotation_v1"));
    assert_eq!(code(client.call::<Value>("host.view_control_run", json!({"command":{"action":"list"}})).unwrap_err()), "native_unavailable");
    assert_eq!(code(client.call::<Value>("host.view_control_ready", json!({})).unwrap_err()), "permission_denied");
    let removed = client.call::<Value>("host.browser_annotation_send", json!({"pty_consent":true,"to_session_id":own.id,
        "run_generation":own.run_generation,"data_b64":"YQ=="})).unwrap_err();
    assert_eq!(removed.data.kind, ddg_agents_proto::rpc::ErrorKind::NotFound);
    assert_eq!(code(client.call::<Value>("host.view_control_run", json!({"session_token":token,
        "command":{"action":"focus","id":other.id}})).unwrap_err()), "permission_denied");
    assert_eq!(code(client.call::<Value>("host.view_control_run", json!({"session_token":token,
        "command":{"action":"create","layout":{"kind":"background"}}})).unwrap_err()), "native_unavailable");
    let removed = client.call::<Value>("host.browser_annotation_send", json!({"to_session_id":own.id,
        "run_generation":own.run_generation,"data_b64":"YQ==","session_token":token})).unwrap_err();
    assert_eq!(removed.data.kind, ddg_agents_proto::rpc::ErrorKind::NotFound);
}

#[test]
fn browser_pointer_rpc_pairs_direct_session_and_operator_connections() {
    let mut sandbox = HostSandbox::new("browser-pointer");
    sandbox.start_host();
    let (parent, token) = session(&sandbox, Some("test-agent"));
    let mut agent = sandbox.connect();
    let mut operator = sandbox.connect();
    let mut other_operator = sandbox.connect();
    let action = json!({"click": true, "x": 0.5, "y": 0.75});
    let send = json!({"session_token": token, "action": action});
    let poll = json!({"hostId": operator.hello["host_id"], "parentId": parent.id, "generation": parent.run_generation, "grant": "random-integration-grant"});
    let send_method = "host.browser_pointer_send";
    let poll_method = "host.browser_pointer_poll";
    assert_eq!(code(agent.call::<Value>(send_method, send.clone()).unwrap_err()), "permission_denied");
    assert_eq!(code(agent.call::<Value>(poll_method, poll.clone()).unwrap_err()), "permission_denied");
    assert_eq!(operator.call::<Value>(poll_method, poll.clone()).unwrap(), json!({"action": null}));
    assert!(agent.call::<Value>("host.browser_agent_request", json!({
        "session_token": token, "request": {"kind":"dom"},
    })).is_err()); // Legacy missing mode remains pointer-only.
    assert_eq!(agent.call::<Value>(send_method, send).unwrap(), json!({"queued": true}));
    assert!(other_operator.call::<Value>(poll_method, poll.clone()).is_err());
    assert_eq!(operator.call::<Value>(poll_method, poll.clone()).unwrap(), json!({"action": action}));
    assert_eq!(operator.call::<Value>(poll_method, poll).unwrap(), json!({"action": null}));
}

#[test]
fn browser_agent_framed_result_requires_live_mode_and_correlates_completion() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ddg_agents_proto::{frame::{CONTROL_CHANNEL, Frame}, rpc::{Request, Response}};

    const POLL: &str = "host.browser_pointer_poll";
    const REQUEST: &str = "host.browser_agent_request";
    let mut sandbox = HostSandbox::new("browser-agent-result");
    sandbox.start_host();
    let (parent, token) = session(&sandbox, Some("test-agent"));
    let mut agent = sandbox.connect();
    let mut operator = sandbox.connect();
    let mut stranger = sandbox.connect();
    let request = |request| json!({"session_token": token, "request": request});
    let mut scope = json!({"hostId": operator.hello["host_id"], "parentId": parent.id,
        "generation": parent.run_generation, "grant": "observe-grant"});
    assert!(agent.call::<Value>(REQUEST, request(json!({"kind":"screenshot"}))).is_err());
    scope["mode"] = json!("invalid");
    assert!(operator.call::<Value>(POLL, scope.clone()).is_err());
    scope["mode"] = json!("observe");
    operator.call::<Value>(POLL, scope.clone()).unwrap();
    assert_eq!(code(agent.call::<Value>(REQUEST, request(json!({"kind":"screenshot","method":"Runtime.evaluate"}))).unwrap_err()), "invalid_params");
    for input in [json!({"kind":"text","text":"hello"}), json!({"kind":"key","key":"Enter"}),
        json!({"kind":"scroll","dx":0,"dy":1})] {
        assert_eq!(code(agent.call::<Value>(REQUEST, request(input)).unwrap_err()), "permission_denied");
    }
    assert!(agent.call::<Value>("host.browser_pointer_send", json!({"session_token":token,
        "action":{"click":true,"x":0.5,"y":0.5}})).is_err());

    let send = |agent: &mut common::HostClient, id, body| {
        let req = Request::new(id, REQUEST, request(body));
        agent.send(Frame::data(CONTROL_CHANNEL, serde_json::to_vec(&req).unwrap()));
    };
    let receive = |agent: &mut common::HostClient, id| {
        let frame = agent.read_where(|frame| frame.channel == CONTROL_CHANNEL
            && serde_json::from_slice::<Value>(&frame.payload).is_ok_and(|r| r["id"] == id));
        serde_json::from_slice::<Response>(&frame.payload).unwrap()
    };
    let work = |operator: &mut common::HostClient, scope: &Value| {
        eventually(|| {
            let reply: Value = operator.call(POLL, scope.clone()).unwrap();
            reply.get("request").cloned()
        })
    };
    send(&mut agent, 101, json!({"kind":"screenshot"}));
    let pending = work(&mut operator, &scope);
    assert_eq!(pending["request"], json!({"kind":"screenshot"}));

    // Enlarge an existing valid JPEG with legal comment segments; exercise a >64 KiB RPC.
    let fixture = include_bytes!("../../ddg-attachment-validate/src/jpeg_fixtures/baseline-restart.jpg");
    let mut jpeg = fixture[..2].to_vec();
    for _ in 0..9 {
        jpeg.extend_from_slice(&[0xff, 0xfe, 0x80, 0]);
        jpeg.resize(jpeg.len() + 32_766, b' ');
    }
    jpeg.extend_from_slice(&fixture[2..]);
    let meta = validate_bytes(Format::Jpeg, &jpeg).unwrap();
    let screenshot = json!({"jpeg": STANDARD.encode(jpeg), "width":meta.width, "height":meta.height});
    let mut complete = scope.clone();
    complete["completed"] = json!({"id":pending["id"], "result":screenshot});
    assert!(stranger.call::<Value>(POLL, complete.clone()).is_err());
    let mut wrong = complete.clone();
    wrong["completed"]["id"] = json!(99);
    operator.call::<Value>(POLL, wrong).unwrap();
    operator.call::<Value>(POLL, complete.clone()).unwrap();
    assert_eq!(receive(&mut agent, 101).result.unwrap(), screenshot);
    operator.call::<Value>(POLL, complete).unwrap(); // Duplicate is ignored.

    send(&mut agent, 102, json!({"kind":"screenshot"}));
    let pending = work(&mut operator, &scope);
    let mut malformed = scope.clone();
    malformed["completed"] = json!({"id":pending["id"], "result":{"jpeg":"/9j/","width":320,"height":200}});
    operator.call::<Value>(POLL, malformed).unwrap();
    assert_eq!(receive(&mut agent, 102).result.unwrap(), json!({"error":"Browser request failed."}));

    send(&mut agent, 105, json!({"kind":"dom"}));
    let pending = work(&mut operator, &scope);
    let mut oversized = scope.clone();
    oversized["completed"] = json!({"id":pending["id"], "result":{"data":"a".repeat(524_288)}});
    operator.call::<Value>(POLL, oversized).unwrap();
    assert_eq!(receive(&mut agent, 105).result.unwrap(), json!({"error":"Browser request failed."}));

    send(&mut agent, 103, json!({"kind":"network"}));
    let pending = work(&mut operator, &scope);
    let mut stop = scope.clone();
    stop["stop"] = json!(true);
    operator.call::<Value>(POLL, stop).unwrap();
    scope["completed"] = json!({"id":pending["id"], "result":{"data":[]}});
    assert!(operator.call::<Value>(POLL, scope.clone()).is_err());
    assert!(receive(&mut agent, 103).error.is_some());

    scope.as_object_mut().unwrap().remove("completed");
    scope["mode"] = json!("control");
    scope["grant"] = json!("control-grant");
    operator.call::<Value>(POLL, scope.clone()).unwrap();
    send(&mut agent, 104, json!({"kind":"text","text":"must not replay"}));
    let pending = work(&mut operator, &scope);
    assert_eq!(pending["request"]["kind"], "text");
    drop(agent);
    eventually(|| operator.call::<Value>(POLL, scope.clone()).err());
    assert!(sandbox.connect().call::<Value>(REQUEST, request(json!({"kind":"text","text":"retry"}))).is_err());
    scope["completed"] = json!({"id":pending["id"], "result":{"data":true}});
    assert!(operator.call::<Value>(POLL, scope).is_err());
}
