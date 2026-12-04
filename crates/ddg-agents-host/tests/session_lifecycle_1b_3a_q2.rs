#![cfg(unix)]

mod common;

use common::{HostSandbox, code, control_note, executor};
use ddg_agents_proto::frame::{Frame, FrameKind, decode_resize};
use ddg_agents_proto::host::{
    ChildCloseStatus, FEATURE_DEFAULT_SIZE_FIT_V1, FEATURE_PARENT_CLOSE_CASCADE_V1,
    FEATURE_PARENT_CLOSE_V1, HostHelloResult, TabCloseCascadeResult,
    RoomCreateResult, RoomVisibility, SessionCreateResult, SessionMoveResult, SessionRestartResult,
    TabAttachResult, TabCloseWithChildrenResult, TabCreateResult, TabRestartResult, TabSplitResult,
};
use ddg_agents_proto::id::encode_base64;
use ddg_agents_proto::terminal::{ControlMode, SessionMessagePayload, SessionRecvResult};
use ddg_agents_vt::Vt;
use serde_json::{Value, json};

fn attach(
    host: &mut common::HostClient,
    id: &str,
    want_control: bool,
    fit: bool,
    cols: u16,
    rows: u16,
) -> TabAttachResult {
    host.call(
        "host.tab_attach",
        json!({
            "tab_id": id, "want_control": want_control, "fit_initial_readonly": fit,
            "cols": cols, "rows": rows,
        }),
    )
    .unwrap()
}

fn readonly(reply: &TabAttachResult, size: (u16, u16), generation: u64) {
    assert_eq!(reply.mode, ControlMode::Readonly);
    assert_eq!((reply.cols, reply.rows), size);
    assert_eq!(reply.run_generation, generation);
}

fn unmeasured_parent(host: &mut common::HostClient) -> RoomCreateResult {
    host.call(
        "host.room_create",
        json!({"cols": 80, "rows": 24, "default_size": true, "executor": executor("exec cat")}),
    )
    .unwrap()
}

#[test]
fn readonly_fit_resizes_default_child_once_and_restart_preserves_fitted_size() {
    let mut sb = HostSandbox::new("readonly-fit");
    sb.start_host();
    let mut host = sb.connect();
    assert!(
        host.hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!(FEATURE_DEFAULT_SIZE_FIT_V1))
    );
    let visible = unmeasured_parent(&mut host);
    let parent = &visible.room.tabs[0].id;
    let (token, _) = sb.get_token(parent);
    let child: SessionCreateResult = host.call("host.session_create", json!({
        "session_token": token,
        "executor": executor("stty -echo; printf 'initial '; stty size; while read line; do printf 'current '; stty size; done"),
    })).unwrap();
    assert_eq!(child.session.parent_session_id.as_ref(), Some(parent));
    assert_eq!(child.session.visibility, RoomVisibility::Hidden);
    let id = &child.session.session_id;

    let passive: TabAttachResult = host
        .call(
            "host.tab_attach",
            json!({
                "tab_id": id, "want_control": false, "cols": 80, "rows": 24, "history_lines": 0,
            }),
        )
        .unwrap();
    readonly(&passive, (80, 24), 1);
    let mut vt = Vt::new(80, 24).unwrap();
    host.read_until(passive.channel, &mut vt, "initial 24 80");

    let first = attach(&mut host, id, false, true, 124, 38);
    readonly(&first, (124, 38), 1);
    for size in [(80, 24), (124, 38)] {
        let frame =
            host.read_where(|f| f.channel == passive.channel && f.kind == FrameKind::Resize);
        assert_eq!(decode_resize(&frame.payload).unwrap(), size);
    }
    let _: Value = host
        .call(
            "host.session_write",
            json!({
                "session_token": token, "session_id": id, "data_b64": encode_base64(b"size\n"),
                "expect_run_generation": 1,
            }),
        )
        .unwrap();
    vt.resize(124, 38);
    host.read_until(passive.channel, &mut vt, "current 38 124");

    let second = attach(&mut host, id, false, true, 100, 30);
    readonly(&second, (124, 38), 1);
    for reply in [&passive, &first, &second] {
        host.send(Frame::close(reply.channel, Vec::new()));
    }
    let reentry = attach(&mut host, id, false, true, 90, 20);
    readonly(&reentry, (124, 38), 1);

    let restarted: SessionRestartResult = host
        .call(
            "host.session_restart",
            json!({"session_token": token, "session_id": id}),
        )
        .unwrap();
    assert_eq!(restarted.session.run_generation, 2);
    readonly(&attach(&mut host, id, false, true, 118, 36), (124, 38), 2);

    let mut controller = sb.connect();
    let control = attach(&mut controller, id, true, false, 144, 42);
    assert_eq!(control.mode, ControlMode::Control);
    assert_eq!((control.cols, control.rows), (144, 42));
    readonly(&attach(&mut host, id, false, true, 99, 29), (144, 42), 2);
}

#[test]
fn readonly_fit_protects_explicit_and_inherited_child_sizes() {
    let mut sb = HostSandbox::new("readonly-explicit");
    sb.start_host();
    let mut host = sb.connect();
    let visible = host.visible();
    let (root_token, _) = sb.get_token(&visible.room.tabs[0].id);
    let parent = host.hidden(&root_token, "exec cat");
    let parent_id = &parent.session.session_id;
    let control = attach(&mut host, parent_id, true, false, 116, 36);
    assert_eq!(control.mode, ControlMode::Control);
    assert_eq!((control.cols, control.rows), (116, 36));
    let (token, _) = sb.get_token(parent_id);
    for (axes, size) in [
        (json!({}), (116, 36)),
        (json!({"cols": 80, "rows": 24}), (80, 24)),
        (json!({"cols": 132}), (132, 36)),
        (json!({"rows": 40}), (116, 40)),
    ] {
        let mut params = axes;
        params["session_token"] = json!(token);
        params["executor"] = json!(executor("exec cat"));
        let child: SessionCreateResult = host.call("host.session_create", params).unwrap();
        readonly(
            &attach(&mut host, &child.session.session_id, false, true, 124, 38),
            size,
            1,
        );
    }
}

#[test]
fn readonly_fit_operator_create_and_tab_restart_follow_provenance() {
    let mut sb = HostSandbox::new("readonly-operator");
    sb.start_host();
    let mut host = sb.connect();
    for default_size in [false, true] {
        let operator: TabCreateResult = host
            .call(
                "host.tab_create",
                json!({
                    "background": true, "cols": 80, "rows": 24, "default_size": default_size,
                    "executor": executor("exec cat"),
                }),
            )
            .unwrap();
        assert!(operator.tab.parent_session_id.is_none());
        let id = &operator.tab.id;
        let initial = if default_size { (124, 38) } else { (80, 24) };
        readonly(&attach(&mut host, id, false, true, 124, 38), initial, 1);
        readonly(&attach(&mut host, id, false, true, 99, 29), initial, 1);

        let restarted: TabRestartResult = host
            .call(
                "host.tab_restart",
                json!({"tab_id": id, "cols": 80, "rows": 24, "default_size": !default_size}),
            )
            .unwrap();
        assert_eq!(restarted.tab.run_generation, 2);
        let replacement = if default_size { (80, 24) } else { (118, 36) };
        readonly(&attach(&mut host, id, false, true, 118, 36), replacement, 2);
    }
}

#[test]
fn readonly_fit_room_create_and_tab_split_forward_default_size() {
    let mut sb = HostSandbox::new("readonly-split");
    sb.start_host();
    let mut host = sb.connect();
    let created: RoomCreateResult = host
        .call(
            "host.room_create",
            json!({"cols": 80, "rows": 24, "default_size": true, "executor": executor("exec cat")}),
        )
        .unwrap();
    let anchor = &created.room.tabs[0].id;
    readonly(&attach(&mut host, anchor, false, true, 124, 38), (124, 38), 1);
    let split: TabSplitResult = host
        .call(
            "host.tab_split",
            json!({
                "anchor_tab_id": anchor, "axis": "horizontal", "cols": 80, "rows": 24,
                "default_size": true, "executor": executor("exec cat"),
            }),
        )
        .unwrap();
    readonly(
        &attach(&mut host, &split.tab.id, false, true, 100, 30),
        (100, 30),
        1,
    );
}

#[test]
fn readonly_fit_session_restart_preserves_unviewed_or_rearms_exited() {
    let mut sb = HostSandbox::new("readonly-restart");
    sb.start_host();
    let mut host = sb.connect();
    let visible = unmeasured_parent(&mut host);
    let (token, _) = sb.get_token(&visible.room.tabs[0].id);
    let unviewed = host.hidden(&token, "exec cat");
    let id = &unviewed.session.session_id;
    let restarted: SessionRestartResult = host
        .call("host.session_restart", json!({"session_token": token, "session_id": id}))
        .unwrap();
    assert_eq!(restarted.session.run_generation, 2);
    readonly(&attach(&mut host, id, false, true, 118, 36), (118, 36), 2);

    // Visible sessions stay in the catalog after exit; hidden sessions are removed.
    let exiting: SessionCreateResult = host
        .call(
            "host.session_create",
            json!({
                "session_token": token, "room_id": visible.room.id, "cols": 132, "rows": 40,
                "executor": executor("read line"),
            }),
        )
        .unwrap();
    let id = &exiting.session.session_id;
    let channel = host.catalog().channel.unwrap();
    let _: Value = host
        .call(
            "host.session_write",
            json!({
                "session_token": token, "session_id": id, "data_b64": encode_base64(b"exit\n"),
                "expect_run_generation": 1,
            }),
        )
        .unwrap();
    host.read_where(|frame| {
        if frame.channel != channel || frame.kind != FrameKind::Data {
            return false;
        }
        let note: Value = serde_json::from_slice(&frame.payload).unwrap();
        note["method"] == "host.catalog_changed"
            && note["params"]["catalog"]["rooms"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|room| room["tabs"].as_array().unwrap())
                .any(|tab| tab["id"] == *id && tab["runtime"]["state"] == "exited")
    });
    let restarted: SessionRestartResult = host
        .call("host.session_restart", json!({"session_token": token, "session_id": id}))
        .unwrap();
    assert_eq!(restarted.session.run_generation, 2);
    readonly(&attach(&mut host, id, false, false, 99, 29), (80, 24), 2);
    readonly(&attach(&mut host, id, false, true, 124, 38), (124, 38), 2);
}

#[test]
fn restart_rotates_token_and_inbox_promotion_keeps_identity_and_hidden_exit_notifies_parent() {
    let mut sb = HostSandbox::new("lifecycle");
    sb.start_host();
    let mut host = sb.connect();
    let visible = host.visible();
    let parent_id = &visible.room.tabs[0].id;
    let (parent_token, parent_room) = sb.get_token(parent_id);
    assert_eq!(parent_room, visible.room.id);

    let child: SessionCreateResult = host
        .call(
            "host.session_create",
            json!({
                "session_token": parent_token, "executor": executor("exec cat"),
                "title": "Bo\nu\u{202e}nd", "parent_session_id": "ses_00000000000000000000000042",
            }),
        )
        .unwrap();
    let id = &child.session.session_id;
    assert_eq!(child.session.visibility, RoomVisibility::Hidden);
    assert_eq!(
        child.session.parent_session_id.as_deref(),
        Some(parent_id.as_str())
    );
    assert_eq!(child.session.title, "Bound");
    let (old_token, original_room) = sb.get_token(id);
    assert_eq!(original_room, child.session.room_id);
    let _: Value = host
        .call(
            "host.msg_send",
            json!({"session_token": parent_token, "to_session_id": id, "data_b64": "b2xk"}),
        )
        .unwrap();

    let restarted: SessionRestartResult = host
        .call(
            "host.session_restart",
            json!({"session_token": parent_token, "session_id": id}),
        )
        .unwrap();
    assert_eq!(&restarted.session.session_id, id);
    assert_eq!(restarted.session.run_generation, 2);
    let (new_token, _) = sb.get_token(id);
    assert!(old_token != new_token);
    assert_eq!(
        code(
            host.call::<Value>("host.session_list", json!({"session_token": old_token}))
                .unwrap_err()
        ),
        "token_revoked"
    );
    let after_restart: SessionRecvResult = host
        .call(
            "host.msg_recv",
            json!({"session_token": new_token, "max_messages": 8, "wait_ms": 0}),
        )
        .unwrap();
    assert!(after_restart.messages.is_empty());

    let promoted: SessionMoveResult = host.call("host.session_move", json!({
        "session_token": new_token, "session_id": id, "target": {"kind":"new_room", "name":"Shown\n\u{200f}"},
    })).unwrap();
    assert_eq!(promoted.session.visibility, RoomVisibility::Visible);
    assert_eq!(&promoted.session.session_id, id);
    assert_eq!(promoted.session.runtime, restarted.session.runtime);
    assert_eq!(
        host.catalog()
            .catalog
            .rooms
            .iter()
            .find(|r| r.id == promoted.session.room_id)
            .unwrap()
            .name
            .as_deref(),
        Some("Shown")
    );
    let no_demotion = host.call::<Value>("host.session_move", json!({
        "session_token": new_token, "session_id": id, "target": {"kind":"existing_room", "room_id": original_room},
    })).unwrap_err();
    assert_eq!(code(no_demotion), "permission_denied");
    let tab_restart: TabRestartResult = host
        .call(
            "host.tab_restart",
            json!({"tab_id": id, "cols":80, "rows":24}),
        )
        .unwrap();
    assert_eq!(tab_restart.tab.run_generation, 3);
    assert_eq!(sb.get_token(id).1, promoted.session.room_id);

    let exiting = host.hidden(&parent_token, "read line; exit 7");
    let exiting_id = &exiting.session.session_id;
    let (exit_token, _) = sb.get_token(exiting_id);
    let channel = host.catalog().channel.unwrap();
    let _: Value = host.call("host.session_write", json!({
        "session_token": parent_token, "session_id": exiting_id, "data_b64": encode_base64(b"finish\n"), "expect_run_generation": 1,
    })).unwrap();
    let first = host.read_where(|frame| {
        if let Some(note) = control_note(frame) {
            return note["method"] == "host.session_exited"
                && note["params"]["session_id"] == *exiting_id;
        }
        frame.channel == channel
            && frame.kind == FrameKind::Data
            && catalog_missing(&frame.payload, exiting_id)
    });
    let exit = control_note(&first).expect("session exit must precede catalog removal");
    assert_eq!(exit["params"]["exit_code"], 7);
    host.read_where(|f| {
        f.channel == channel && f.kind == FrameKind::Data && catalog_missing(&f.payload, exiting_id)
    });
    assert_eq!(
        code(
            host.call::<Value>("host.session_list", json!({"session_token": exit_token}))
                .unwrap_err()
        ),
        "token_revoked"
    );
    let inbox: SessionRecvResult = host
        .call(
            "host.msg_recv",
            json!({"session_token": parent_token, "max_messages":8, "wait_ms":1000}),
        )
        .unwrap();
    assert_eq!(inbox.messages.len(), 1);
    assert_eq!(inbox.messages[0].from_session_id, *exiting_id);
    assert_eq!(
        inbox.messages[0].payload,
        SessionMessagePayload::SessionExited {
            session_id: exiting_id.clone(),
            room_id: exiting.session.room_id,
            run_generation: 1,
            exit_code: Some(7),
        }
    );
}

#[test]
fn parent_close_advertises_and_ends_only_approved_runs() {
    let mut sb = HostSandbox::new("parent-close");
    sb.start_host();
    let mut operator = sb.connect();
    let hello: HostHelloResult = operator
        .call(
            "hello",
            json!({"protocol_version": ddg_agents_proto::terminal::PROTOCOL_VERSION}),
        )
        .unwrap();
    assert!(
        hello
            .features
            .iter()
            .any(|feature| feature == FEATURE_PARENT_CLOSE_V1)
    );
    let visible = operator.visible();
    let parent = &visible.room.tabs[0];
    let (parent_token, _) = sb.get_token(&parent.id);
    let mut bridge = sb.connect();
    let first = bridge.hidden(&parent_token, "exec cat").session;
    let second = bridge.hidden(&parent_token, "exec cat").session;
    let request = json!({
        "host_id": hello.host_id, "request_id": "integration-parent-close",
        "parent": {"tab_id": parent.id, "run_generation": parent.run_generation},
        "children": [
            {"tab_id": second.session_id, "run_generation": second.run_generation},
            {"tab_id": first.session_id, "run_generation": first.run_generation},
        ]
    });
    let (first_token, _) = sb.get_token(&first.session_id);
    let grandchild = bridge.hidden(&first_token, "exec cat").session;
    let late_child = bridge.hidden(&parent_token, "exec cat").session;

    let denied = bridge
        .call::<Value>("host.tab_close_with_children", request.clone())
        .unwrap_err();
    assert_eq!(code(denied), "permission_denied");
    let result: TabCloseWithChildrenResult = operator
        .call("host.tab_close_with_children", request.clone())
        .unwrap();
    assert!(result.removed_room);
    assert_eq!(result.children.len(), 2);
    for (outcome, expected) in result.children.iter().zip([&second, &first]) {
        assert_eq!(outcome.tab_id, expected.session_id);
        assert_eq!(outcome.run_generation, expected.run_generation);
        assert_eq!(outcome.status, ChildCloseStatus::Ended);
    }
    assert_eq!(
        operator
            .call::<TabCloseWithChildrenResult>("host.tab_close_with_children", request)
            .unwrap(),
        result
    );
    let catalog = operator.catalog().catalog;
    let contains = |id| {
        catalog
            .rooms
            .iter()
            .flat_map(|room| &room.tabs)
            .any(|tab| tab.id == id)
    };
    for id in [&parent.id, &first.session_id, &second.session_id] {
        assert!(!contains(id.as_str()), "{id}");
    }
    for id in [&grandchild.session_id, &late_child.session_id] {
        assert!(contains(id.as_str()), "{id}");
    }
    assert_eq!(
        code(
            bridge
                .call::<Value>("host.session_list", json!({"session_token": first_token}))
                .unwrap_err()
        ),
        "token_revoked"
    );
}

#[test]
fn cascade_close_recurses_but_leaves_a_promoted_branch_running() {
    let mut sb = HostSandbox::new("cascade-close");
    sb.start_host();
    let mut operator = sb.connect();
    let hello: HostHelloResult = operator
        .call(
            "hello",
            json!({"protocol_version": ddg_agents_proto::terminal::PROTOCOL_VERSION}),
        )
        .unwrap();
    assert!(hello.features.iter().any(|f| f == FEATURE_PARENT_CLOSE_CASCADE_V1));
    let visible = operator.visible();
    let parent = &visible.room.tabs[0];
    let (parent_token, _) = sb.get_token(&parent.id);
    let mut bridge = sb.connect();
    let child = bridge.hidden(&parent_token, "exec cat").session;
    let (child_token, _) = sb.get_token(&child.session_id);
    let grandchild = bridge.hidden(&child_token, "exec cat").session;
    let promoted = bridge.hidden(&parent_token, "exec cat").session;
    let (promoted_token, _) = sb.get_token(&promoted.session_id);
    let survivor = bridge.hidden(&promoted_token, "exec cat").session;
    operator.call::<SessionMoveResult>("host.tab_move", json!({
        "tab_id": promoted.session_id,
        "target": {"kind": "new_room"}
    })).unwrap();
    let request = json!({
        "host_id": hello.host_id, "request_id": "integration-cascade",
        "parent": {"tab_id": parent.id, "run_generation": parent.run_generation}
    });
    assert_eq!(code(bridge.call::<Value>("host.tab_close_cascade", request.clone()).unwrap_err()), "permission_denied");
    let result: TabCloseCascadeResult = operator.call("host.tab_close_cascade", request.clone()).unwrap();
    assert!(result.removed_room);
    assert_eq!(result.descendants.len(), 2);
    for (outcome, expected) in result.descendants.iter().zip([&child, &grandchild]) {
        assert_eq!(outcome.tab_id, expected.session_id);
        assert_eq!(outcome.run_generation, expected.run_generation);
        assert_eq!(outcome.status, ChildCloseStatus::Ended);
    }
    assert_eq!(operator.call::<TabCloseCascadeResult>("host.tab_close_cascade", request).unwrap(), result);
    let catalog = operator.catalog().catalog;
    let find = |id: &str| catalog.rooms.iter().flat_map(|room| &room.tabs).find(|tab| tab.id == id);
    for id in [&parent.id, &child.session_id, &grandchild.session_id] {
        assert!(find(id).is_none(), "{id}");
    }
    for id in [&promoted.session_id, &survivor.session_id] {
        assert!(find(id).unwrap().pty_id.is_some(), "{id}");
    }
}

fn catalog_missing(bytes: &[u8], session: &str) -> bool {
    let note: Value = serde_json::from_slice(bytes).unwrap();
    note["method"] == "host.catalog_changed"
        && !note["params"]["catalog"]["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|room| {
                room["tabs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tab| tab["id"] == session)
            })
}
