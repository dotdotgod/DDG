use super::*;
use ddg_agents_proto::frame::{FrameKind, INITIAL_CREDIT, decode_header, decode_resize};
use ddg_agents_proto::id::encode_base64;
use ddg_agents_proto::terminal::{ControlLease, SessionMessage, SessionMessagePayload};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::mpsc::Receiver;
use std::task::Poll;

pub(crate) const SESSION: &str = "ses_00000000000000000000000001";

fn connection(core: &Core) -> Arc<Conn> {
    Arc::new(Conn::new(core.next_scoped_id().unwrap()))
}

pub(crate) fn freeze_fence_clock(core: &Core) {
    *core.fence_clock.lock().unwrap() = Some(Instant::now());
}

async fn fenced_pty(
    core: &Core,
    holder: &Receiver<Vec<u8>>,
) -> (Arc<Conn>, PtyLeaseFenceAcquireParams) {
    freeze_fence_clock(core);
    let pty_id = spawn(core, holder, 7, false).await;
    let owner = connection(core);
    let expect_epoch = force_claim(core, &owner, pty_id);
    let params = PtyLeaseFenceAcquireParams {
        pty_id,
        session_id: SESSION.into(),
        run_generation: 7,
        conn_id: owner.id,
        expect_epoch,
        ttl_ms: 500,
    };
    (owner, params)
}

fn force_claim(core: &Core, conn: &Arc<Conn>, pty_id: u32) -> u64 {
    core.claim_control(
        conn,
        PtyClaimControlParams {
            pty_id,
            force: true,
        },
    )
    .unwrap()
    .control_epoch
}

fn acquire(
    core: &Core,
    owner: &Arc<Conn>,
    p: &PtyLeaseFenceAcquireParams,
) -> PtyLeaseFenceCommitAndReleaseParams {
    let fence = core.lease_fence_acquire(owner, p.clone()).unwrap();
    assert_eq!(fence.boot_generation, core.identity.boot_generation);
    PtyLeaseFenceCommitAndReleaseParams {
        fence_id: fence.fence_id,
    }
}

fn denied<T: std::fmt::Debug>(result: Result<T, RpcError>) {
    assert_eq!(result.unwrap_err().data.kind, ErrorKind::PermissionDenied);
}

#[tokio::test]
async fn lease_fence_serializes_claim_and_commit_both_orders() {
    let (core, holder) = core();
    let (owner, p) = fenced_pty(&core, &holder).await;
    let contender = connection(&core);
    let commit = acquire(&core, &owner, &p);
    let force = PtyClaimControlParams {
        pty_id: p.pty_id,
        force: true,
    };
    assert_eq!(
        core.claim_control(&contender, force).unwrap_err().data.kind,
        ErrorKind::ControlDenied
    );
    assert!(
        core.lease_fence_commit_and_release(&owner, commit.clone())
            .unwrap()
            .committed
    );
    assert_eq!(force_claim(&core, &contender, p.pty_id), p.expect_epoch + 1);
    assert_eq!(force_claim(&core, &owner, p.pty_id), p.expect_epoch + 2);
    denied(core.lease_fence_acquire(&owner, p));
    denied(core.lease_fence_commit_and_release(&owner, commit));
}

#[tokio::test]
async fn lease_fence_validates_target_and_caller_and_is_single_use() {
    let (core, holder) = core();
    let (owner, p) = fenced_pty(&core, &holder).await;
    let foreign = connection(&core);
    denied(core.lease_fence_acquire(&foreign, p.clone()));
    denied(core.lease_fence_acquire(
        &foreign,
        PtyLeaseFenceAcquireParams {
            conn_id: foreign.id,
            ..p.clone()
        },
    ));
    for bad in [
        PtyLeaseFenceAcquireParams {
            pty_id: p.pty_id + 1,
            ..p.clone()
        },
        PtyLeaseFenceAcquireParams {
            session_id: "other".into(),
            ..p.clone()
        },
        PtyLeaseFenceAcquireParams {
            run_generation: 8,
            ..p.clone()
        },
        PtyLeaseFenceAcquireParams {
            expect_epoch: p.expect_epoch + 1,
            ..p.clone()
        },
    ] {
        denied(core.lease_fence_acquire(&owner, bad));
    }
    for ttl_ms in [0, 1, 499, 501] {
        assert_eq!(
            core.lease_fence_acquire(
                &owner,
                PtyLeaseFenceAcquireParams {
                    ttl_ms,
                    ..p.clone()
                }
            )
            .unwrap_err()
            .data
            .kind,
            ErrorKind::InvalidParams
        );
    }
    let commit = acquire(&core, &owner, &p);
    denied(core.lease_fence_acquire(&owner, p.clone()));
    denied(core.lease_fence_commit_and_release(&foreign, commit.clone()));
    let release = PtyReleaseControlParams { pty_id: p.pty_id };
    assert!(
        !core
            .release_control(&foreign, release.clone())
            .unwrap()
            .released
    );
    assert_eq!(
        core.release_control(&owner, release.clone())
            .unwrap_err()
            .data
            .kind,
        ErrorKind::ControlDenied
    );
    assert!(
        core.lease_fence_commit_and_release(&owner, commit.clone())
            .unwrap()
            .committed
    );
    denied(core.lease_fence_commit_and_release(&owner, commit));
    assert!(core.release_control(&owner, release).unwrap().released);
}

#[tokio::test]
async fn lease_fence_expiry_unblocks_handover_without_release() {
    let (core, holder) = core();
    let (owner, p) = fenced_pty(&core, &holder).await;
    let now = core.fence_now();
    let commit = acquire(&core, &owner, &p);
    *core.fence_clock.lock().unwrap() = Some(now + Duration::from_millis(500));
    denied(core.lease_fence_commit_and_release(&owner, commit));
    assert_eq!(
        force_claim(&core, &connection(&core), p.pty_id),
        p.expect_epoch + 1
    );
}

#[tokio::test]
async fn lease_fence_disconnect_revokes_owner_and_unblocks_handover() {
    let (core, holder) = core();
    let (owner, p) = fenced_pty(&core, &holder).await;
    let commit = acquire(&core, &owner, &p);
    core.disconnect_conn(&owner);
    denied(core.lease_fence_commit_and_release(&owner, commit.clone()));
    denied(core.lease_fence_acquire(&owner, p.clone()));
    let reconnected = connection(&core);
    assert_ne!(reconnected.id, owner.id);
    assert_eq!(
        force_claim(&core, &reconnected, p.pty_id),
        p.expect_epoch + 1
    );
    denied(core.lease_fence_commit_and_release(&reconnected, commit));
}

#[tokio::test]
async fn lease_fence_revoked_by_exit_or_replaced_run() {
    let (core, holder) = core();
    let (owner, p) = fenced_pty(&core, &holder).await;
    let commit = acquire(&core, &owner, &p);
    let next_id = spawn(&core, &holder, 8, false).await;
    denied(core.lease_fence_commit_and_release(&owner, commit));
    denied(core.lease_fence_acquire(&owner, p.clone()));
    let latest = PtyLeaseFenceAcquireParams {
        pty_id: next_id,
        run_generation: 8,
        expect_epoch: force_claim(&core, &owner, next_id),
        ..p
    };
    let commit = acquire(&core, &owner, &latest);
    core.handle_exited(
        next_id,
        hproto::HolderExit {
            code: Some(0),
            signal: None,
        },
    );
    denied(core.lease_fence_commit_and_release(&owner, commit));
}

#[tokio::test]
async fn lease_fence_core_replacement_does_not_reuse_old_ids() {
    let dir = std::env::temp_dir().join(format!("ddg-fence-{}", paths::random_hex()));
    let paths = Paths {
        state_dir: dir.clone(),
        run_dir: dir.clone(),
        terminal_sock: dir.join("terminal.sock"),
        holder_sock: dir.join("holder.sock"),
        lock_file: dir.join("terminal.lock"),
        server_json: dir.join("server.json"),
    };
    let build = |adopted| {
        let (tx, rx) = mpsc::channel();
        let identity = load_or_bump_identity(&paths, adopted).unwrap();
        (
            Core::new(identity, tx, HashMap::new(), 1, false, "test".into()),
            rx,
        )
    };
    let (original, holder) = build(false);
    let (owner, p) = fenced_pty(&original, &holder).await;
    let old = acquire(&original, &owner, &p);
    original.handle_holder_disconnect();
    denied(original.lease_fence_commit_and_release(&owner, old.clone()));
    let (replacement, holder) = build(true);
    let (new_owner, new_params) = fenced_pty(&replacement, &holder).await;
    std::fs::remove_dir_all(dir).unwrap();
    // Same holder epoch, PTY and lease epoch: only the Core namespace differs.
    assert_eq!(
        original.identity.boot_generation,
        replacement.identity.boot_generation
    );
    assert_eq!(
        (p.pty_id, p.expect_epoch),
        (new_params.pty_id, new_params.expect_epoch)
    );
    assert_ne!(owner.id, new_owner.id);
    let new = acquire(&replacement, &new_owner, &new_params);
    assert_ne!(old.fence_id, new.fence_id);
    denied(replacement.lease_fence_acquire(&new_owner, p));
    denied(replacement.lease_fence_commit_and_release(&new_owner, old));
    assert!(
        replacement
            .lease_fence_commit_and_release(&new_owner, new)
            .unwrap()
            .committed
    );
}

pub(crate) fn core() -> (Core, Receiver<Vec<u8>>) {
    let (tx, rx) = mpsc::channel();
    (
        Core::new(
            ServerIdentity {
                server_id: "test".into(),
                boot_generation: 1,
                core_generation: 1,
            },
            tx,
            HashMap::new(),
            1,
            false,
            "test".into(),
        ),
        rx,
    )
}

pub(crate) async fn spawn(
    core: &Core,
    holder: &Receiver<Vec<u8>>,
    run_generation: u64,
    default_size: bool,
) -> u32 {
    let params = PtySpawnParams {
        session_id: SESSION.into(),
        run_generation,
        cols: 80,
        rows: 24,
        default_size,
        cwd: None,
        argv: None,
        env: None,
        auth_policy: SpawnAuthPolicy::SessionBridge,
    };
    let (result, ()) = tokio::join!(core.spawn_pty(params), async {
        let bytes = holder.try_recv().unwrap();
        let (kind, pty_id, payload) = hproto::read_frame(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(kind, hproto::SPAWN);
        let spec: hproto::HolderSpawn = hproto::parse_json(&payload).unwrap();
        assert_eq!(
            (&*spec.session_id, spec.run_generation),
            (SESSION, run_generation)
        );
        core.handle_spawned(
            pty_id,
            hproto::HolderSpawned {
                pid: 999,
                session_id: spec.session_id,
                run_generation: spec.run_generation,
            },
        );
    });
    result.unwrap().pty_id
}

fn message() -> SessionSendParams {
    SessionSendParams {
        to_session_id: SESSION.into(),
        from_session_id: SESSION.into(),
        from_host_id: "test".into(),
        is_remote: false,
        payload: SessionMessagePayload::Message {
            data_b64: "Zg==".into(),
        },
    }
}

fn recv(wait_ms: u64) -> SessionRecvParams {
    SessionRecvParams {
        session_id: SESSION.into(),
        max_messages: 256,
        wait_ms,
    }
}

fn inbox(core: &Core) -> (Arc<Conn>, u32) {
    let conn = Arc::new(Conn::new(core.next_scoped_id().unwrap()));
    let result = core
        .inbox_subscribe(
            &conn,
            SessionInboxSubscribeParams {
                session_id: SESSION.into(),
            },
        )
        .unwrap();
    conn.with_outbox(|out| out.resume(result.channel));
    (conn, result.channel)
}

fn spend_credit(conn: &Conn, channel: u32, bytes: usize) {
    conn.with_outbox(|out| assert!(out.data(channel, &vec![b'x'; bytes])));
    while conn.next_frame().is_some() {}
}

fn frame(conn: &Conn, channel: u32, kind: FrameKind) -> Vec<u8> {
    let bytes = conn.next_frame().expect("expected frame");
    let (actual_channel, actual_kind, len) = decode_header(bytes[..9].try_into().unwrap()).unwrap();
    assert_eq!(
        (actual_channel, actual_kind, len),
        (channel, kind, bytes.len() - 9)
    );
    bytes[9..].to_vec()
}

#[test]
fn recovery_releases_exited_pty_and_preserves_live_metadata() {
    let (mut core, mut holder) = LocalStream::pair().unwrap();
    let mut exited = hproto::HeldPty {
        pty_id: 9,
        pid: 99,
        cols: 80,
        rows: 24,
        exit: None,
        raw_offset: 0,
        session_id: SESSION.into(),
        run_generation: 7,
    };
    let live = exited.clone();
    exited.pty_id = 11;
    exited.exit = Some(hproto::HolderExit {
        code: Some(0),
        signal: None,
    });
    let welcome = hproto::HolderWelcome {
        version: 1,
        instance: "test".into(),
        pid: 1,
        ptys: vec![live, exited],
        features: vec![],
    };
    // Wait for RELEASE before sending tails, so deferred release deadlocks/fails.
    core.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    holder
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let exchange = std::thread::spawn(move || {
        holder
            .write_all(&hproto::encode_json(hproto::WELCOME, 0, &welcome))
            .unwrap();
        assert_eq!(
            hproto::read_frame(&mut holder).unwrap(),
            Some((hproto::RELEASE, 11, vec![]))
        );
        holder
            .write_all(&hproto::encode_frame(hproto::TAIL, 9, b"live"))
            .unwrap();
        holder
            .write_all(&hproto::encode_frame(hproto::TAIL, 11, b"exited"))
            .unwrap();
    });
    let (ptys, next_id, holder_fg_pgrp, instance) = recover_ptys(&mut core).unwrap();
    assert_eq!(instance, "test");
    assert!(!holder_fg_pgrp);
    exchange.join().unwrap();
    assert_eq!((ptys.len(), next_id), (1, 12));
    assert_eq!(
        (&*ptys[&9].session_id, ptys[&9].run_generation),
        (SESSION, 7)
    );
    assert!(ptys[&9].vt.plain_text().contains("live"));
    assert!(ptys[&9].initial_viewport_fitted);

    let (tx, rx) = mpsc::channel();
    let core = Core::new(
        ServerIdentity {
            server_id: "test".into(),
            boot_generation: 2,
            core_generation: 2,
        },
        tx,
        ptys,
        next_id,
        holder_fg_pgrp,
        instance,
    );
    assert!(!core.list_ptys()[0].awaiting_initial_fit);
    let (_, readonly) = viewport_attach(&core, 9, false, true, (132, 40));
    assert_eq!(
        (readonly.mode, readonly.cols, readonly.rows),
        (ControlMode::Readonly, 80, 24)
    );
    assert!(rx.try_recv().is_err());
}

fn viewport_attach(
    core: &Core,
    pty_id: u32,
    want_control: bool,
    fit_initial_readonly: bool,
    (cols, rows): (u16, u16),
) -> (Arc<Conn>, PtyAttachResult) {
    let conn = Arc::new(Conn::new(core.next_scoped_id().unwrap()));
    let attached = core
        .attach(
            &conn,
            PtyAttachParams {
                pty_id,
                want_control,
                fit_initial_readonly,
                cols,
                rows,
                history_lines: 0,
            },
        )
        .unwrap();
    conn.with_outbox(|out| out.resume(attached.channel));
    (conn, attached)
}

#[tokio::test]
async fn readonly_fit_resizes_holder_vt_and_viewers_without_granting_control() {
    let (core, holder) = core();
    let id = spawn(&core, &holder, 1, true).await;
    core.handle_output(id, b"first paint");
    assert!(core.list_ptys()[0].awaiting_initial_fit);
    let (automation, passive) = viewport_attach(&core, id, false, false, (100, 30));
    assert_eq!((passive.cols, passive.rows), (80, 24));
    assert!(core.list_ptys()[0].awaiting_initial_fit);
    while automation.next_frame().is_some() {}

    let sub = Arc::new(Conn::new(core.next_scoped_id().unwrap()));
    let channel = core.subscribe(&sub).channel.unwrap();
    sub.with_outbox(|out| out.resume(channel));
    let (viewer, fitted) = viewport_attach(&core, id, false, true, (132, 40));
    assert_eq!(
        (fitted.mode, fitted.control_epoch),
        (ControlMode::Readonly, passive.control_epoch)
    );
    assert_eq!((fitted.cols, fitted.rows), (132, 40));
    assert!(!core.list_ptys()[0].awaiting_initial_fit);
    let command = holder.try_recv().unwrap();
    let (kind, pty_id, payload) = hproto::read_frame(&mut command.as_slice())
        .unwrap()
        .unwrap();
    assert_eq!((kind, pty_id), (hproto::RESIZE, id));
    let size: hproto::HolderSize = hproto::parse_json(&payload).unwrap();
    assert_eq!((size.cols, size.rows), (132, 40));

    for (conn, ch) in [(&automation, passive.channel), (&viewer, fitted.channel)] {
        assert_eq!(
            decode_resize(&frame(conn, ch, FrameKind::Resize)).unwrap(),
            (132, 40)
        );
    }
    let paint = frame(&viewer, fitted.channel, FrameKind::Data);
    {
        let state = core.lock();
        let pty = &state.ptys[&id];
        assert_eq!(pty.vt.size(), (132, 40));
        assert_eq!(paint, pty.vt.paint(0));
        assert!(pty.control.current().is_none());
        assert!(pty.viewers.iter().all(|v| v.granted_epoch.is_none()));
    }
    let event: Notification =
        serde_json::from_slice(&frame(&sub, channel, FrameKind::Data)).unwrap();
    assert_eq!(event.method, "pty.event");
    assert_eq!(
        event.params["event"],
        json!(PtyEvent::Resized {
            pty_id: id,
            session_id: SESSION.into(),
            run_generation: 1,
            cols: 132,
            rows: 40,
        })
    );
    assert!(sub.next_frame().is_none(), "no ControlChanged event");

    core.viewer_input(&viewer, fitted.channel, b"not authorized");
    core.viewer_resize(&viewer, fitted.channel, 100, 30);
    for _ in 0..2 {
        let denied: Notification =
            serde_json::from_slice(&frame(&viewer, 0, FrameKind::Data)).unwrap();
        assert_eq!(denied.method, "pty.control_denied");
    }
    assert!(holder.try_recv().is_err(), "no observer input or resize");

    let (third, late) = viewport_attach(&core, id, false, true, (100, 30));
    assert_eq!((late.cols, late.rows), (132, 40));
    for (conn, channel) in [
        (&automation, passive.channel),
        (&viewer, fitted.channel),
        (&third, late.channel),
    ] {
        core.detach_channel(conn, channel);
    }
    assert!(core.lock().ptys[&id].viewers.is_empty());
    let (_, reentry) = viewport_attach(&core, id, false, true, (80, 24));
    assert_eq!((reentry.cols, reentry.rows), (132, 40));
    assert!(holder.try_recv().is_err());
    assert!(sub.next_frame().is_none());
}

#[tokio::test]
async fn readonly_fit_protects_explicit_80_by_24() {
    let (core, holder) = core();
    let id = spawn(&core, &holder, 1, false).await;
    assert!(!core.list_ptys()[0].awaiting_initial_fit);
    let (_, readonly) = viewport_attach(&core, id, false, true, (132, 40));
    assert_eq!(
        (readonly.mode, readonly.cols, readonly.rows),
        (ControlMode::Readonly, 80, 24)
    );
    assert!(holder.try_recv().is_err());
}

#[tokio::test]
async fn readonly_fit_consumes_same_size_but_not_invalid_sizing() {
    let (core, holder) = core();
    let id = spawn(&core, &holder, 1, true).await;
    for size in [(0, 0), (80, 0), (0, 24)] {
        let (_, invalid) = viewport_attach(&core, id, false, true, size);
        assert_eq!((invalid.cols, invalid.rows), (80, 24));
        assert!(core.list_ptys()[0].awaiting_initial_fit);
    }
    let (_, same) = viewport_attach(&core, id, false, true, (80, 24));
    assert_eq!((same.cols, same.rows), (80, 24));
    assert!(!core.list_ptys()[0].awaiting_initial_fit);
    let (_, late) = viewport_attach(&core, id, false, true, (132, 40));
    assert_eq!((late.cols, late.rows), (80, 24));
    assert!(holder.try_recv().is_err());

    let id = spawn(&core, &holder, 2, true).await;
    viewport_attach(&core, id, false, true, (0, 0));
    let (_, valid) = viewport_attach(&core, id, false, true, (u16::MAX, u16::MAX));
    assert_eq!((valid.cols, valid.rows), (500, 300));
}

#[tokio::test]
async fn readonly_fit_respects_active_and_previous_controllers() {
    for initial_size in [(100, 30), (0, 0)] {
        let (core, holder) = core();
        let id = spawn(&core, &holder, 1, true).await;
        let (controller, attached) = viewport_attach(&core, id, true, false, initial_size);
        assert_eq!(attached.mode, ControlMode::Control);
        let lease = core.lock().ptys[&id].control.current().unwrap();
        let (viewer, readonly) = viewport_attach(&core, id, false, true, (132, 40));
        assert_eq!(
            (readonly.mode, readonly.control_epoch),
            (ControlMode::Readonly, lease.epoch)
        );
        assert_eq!(
            (readonly.cols, readonly.rows),
            (attached.cols, attached.rows)
        );
        assert_eq!(core.lock().ptys[&id].control.current(), Some(lease));
        core.detach_channel(&viewer, readonly.channel);

        if initial_size == (0, 0) {
            assert!(holder.try_recv().is_err());
            assert!(core.list_ptys()[0].awaiting_initial_fit);
            core.viewer_resize(&controller, attached.channel, 100, 30);
        }
        assert!(!core.list_ptys()[0].awaiting_initial_fit);
        let _ = holder.try_recv().unwrap();
        core.detach_channel(&controller, attached.channel);
        assert!(core.lock().ptys[&id].control.current().is_none());
        let (_, readonly) = viewport_attach(&core, id, false, true, (132, 40));
        assert_eq!((readonly.cols, readonly.rows), (100, 30));
        assert!(holder.try_recv().is_err());
    }
}

#[tokio::test]
async fn validates_screen_and_input_and_preserves_gui_control() {
    let (core, holder) = core();
    let pty_id = spawn(&core, &holder, 7, false).await;
    core.handle_output(pty_id, "ignore\r\n한글🙂\r\n".as_bytes());
    let read = |lines, max_bytes| {
        core.read_screen(SessionReadScreenParams {
            session_id: SESSION.into(),
            lines,
            max_bytes,
        })
    };
    for (lines, max_bytes) in [(0, 1), (1, 0), (2001, 1), (1, 262_145)] {
        assert_eq!(
            read(lines, max_bytes).unwrap_err().data.code.as_deref(),
            Some("invalid_params")
        );
    }
    for (len, text, truncated) in [(5, "한", true), (9, "한글", true), (10, "한글🙂", false)]
    {
        let result = read(1, len).unwrap();
        assert_eq!(
            (&*result.text, result.run_generation, result.truncated),
            (text, 7, truncated)
        );
    }
    let gui = Arc::new(Conn::new(1));
    let attached = core
        .attach(
            &gui,
            PtyAttachParams {
                pty_id,
                want_control: true,
                cols: 80,
                rows: 24,
                history_lines: 0,
                fit_initial_readonly: false,
            },
        )
        .unwrap();
    assert_eq!(attached.mode, ControlMode::Control);
    let events = Arc::new(Conn::new(2));
    let channel = core.subscribe(&events).channel.unwrap();
    events.with_outbox(|out| out.resume(channel));
    let write = |data_b64, expect_run_generation| {
        core.write_input(SessionWriteInputParams {
            session_id: SESSION.into(),
            data_b64,
            expect_run_generation,
            from_session_id: "caller".into(),
            from_host_id: "host".into(),
            is_remote: true,
        })
    };
    for bad in [
        String::new(),
        "!!!!".into(),
        encode_base64(&vec![0; 65_537]),
    ] {
        assert_eq!(
            write(bad, None).unwrap_err().data.code.as_deref(),
            Some("invalid_params")
        );
    }
    assert_eq!(
        write("Zg==".into(), Some(6))
            .unwrap_err()
            .data
            .code
            .as_deref(),
        Some("generation_mismatch")
    );
    assert!(holder.try_recv().is_err());
    let result = write("Zm9v".into(), Some(7)).unwrap();
    assert_eq!((result.byte_len, result.run_generation), (3, 7));
    assert_eq!(
        holder.try_recv().unwrap(),
        hproto::encode_frame(hproto::INPUT, pty_id, b"foo")
    );
    assert_eq!(
        core.list_ptys()[0].controller,
        Some(ControlLease {
            conn_id: gui.id,
            epoch: attached.control_epoch
        })
    );
    let event: serde_json::Value =
        serde_json::from_slice(&frame(&events, channel, FrameKind::Data)).unwrap();
    assert_eq!(
        event["params"]["event"],
        json!({
            "type": "external_input", "session_id": SESSION, "pty_id": pty_id, "run_generation": 7,
            "byte_len": 3, "from_session_id": "caller", "from_host_id": "host", "is_remote": true,
        })
    );
}

#[tokio::test]
async fn mailbox_waits_and_purges_on_generation_bump_exit_and_kill() {
    let (core, holder) = core();
    assert_eq!(
        core.session_send(message())
            .unwrap_err()
            .data
            .code
            .as_deref(),
        Some("session_not_found")
    );
    let old = spawn(&core, &holder, 1, false).await;
    let (result, ()) = tokio::join!(core.session_recv(recv(1000)), async {
        core.session_send(message()).unwrap();
    });
    assert_eq!(result.unwrap().messages.len(), 1);
    assert!(
        core.session_recv(recv(1))
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    assert_eq!(
        core.session_recv(SessionRecvParams {
            max_messages: 0,
            ..recv(0)
        })
        .await
        .unwrap_err()
        .data
        .code
        .as_deref(),
        Some("invalid_params")
    );
    assert_eq!(
        core.session_send(SessionSendParams {
            payload: SessionMessagePayload::Message {
                data_b64: "!".into()
            },
            ..message()
        })
        .unwrap_err()
        .data
        .code
        .as_deref(),
        Some("invalid_params")
    );

    let (sub, ch) = inbox(&core);
    spend_credit(&sub, ch, INITIAL_CREDIT);
    let id = core.session_send(message()).unwrap().message_id;
    assert!(sub.next_frame().is_none());
    sub.with_outbox(|out| out.credit(ch, 512));
    core.refill_inbox(&sub);
    let bytes = frame(&sub, ch, FrameKind::Data);
    let delivered: SessionMessage = serde_json::from_slice(&bytes).unwrap();
    spend_credit(&sub, ch, 512 - bytes.len());
    assert_eq!(delivered.message_id, id);
    assert!(ddg_agents_proto::id::parse_message_id(&id).is_ok());
    assert!(
        core.session_recv(recv(0))
            .await
            .unwrap()
            .messages
            .is_empty()
    );

    let (wait, new) = tokio::join!(core.session_recv(recv(1000)), async {
        // Leave a message in the old generation's queue behind the stalled stream.
        core.session_send(message()).unwrap();
        assert!(sub.next_frame().is_none());
        spawn(&core, &holder, 2, false).await
    });
    assert!(wait.unwrap().messages.is_empty());
    frame(&sub, ch, FrameKind::Close);
    assert!(
        core.session_recv(recv(0))
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    core.session_send(message()).unwrap();
    let exit = hproto::HolderExit {
        code: Some(0),
        signal: None,
    };
    core.handle_exited(old, exit);
    assert_eq!(
        holder.try_recv().unwrap(),
        hproto::encode_frame(hproto::RELEASE, old, &[])
    );
    assert_eq!(core.session_recv(recv(0)).await.unwrap().messages.len(), 1);
    let (sub, ch) = inbox(&core);
    spend_credit(&sub, ch, INITIAL_CREDIT);
    let (wait, ()) = tokio::join!(core.session_recv(recv(1000)), async {
        core.session_send(message()).unwrap();
        core.handle_exited(new, exit);
    });
    assert!(wait.unwrap().messages.is_empty());
    frame(&sub, ch, FrameKind::Close);
    assert_eq!(
        holder.try_recv().unwrap(),
        hproto::encode_frame(hproto::RELEASE, new, &[])
    );

    let pty_id = spawn(&core, &holder, 3, false).await;
    let (sub, ch) = inbox(&core);
    spend_credit(&sub, ch, INITIAL_CREDIT);
    core.session_send(message()).unwrap();
    let (result, ()) = tokio::join!(core.kill_pty(PtyKillParams { pty_id }), async {
        frame(&sub, ch, FrameKind::Close);
        assert!(core.session_send(message()).is_err());
        core.handle_exited(pty_id, exit);
    });
    result.unwrap();
}

fn kill_with_test_timeouts(
    core: &Core,
    pty_id: u32,
) -> impl Future<Output = Result<PtyKillResult, RpcError>> + '_ {
    core.kill_pty_with_timeouts(
        PtyKillParams { pty_id },
        #[cfg(unix)]
        Duration::from_millis(30),
        Duration::from_millis(50),
        Duration::from_millis(80),
    )
}

async fn expect_kill_signal(
    mut kill: Pin<&mut impl Future<Output = Result<PtyKillResult, RpcError>>>,
    holder: &Receiver<Vec<u8>>,
    pty_id: u32,
    signal: i32,
) {
    poll_fn(|cx| {
        assert!(kill.as_mut().poll(cx).is_pending());
        match holder.try_recv() {
            Ok(bytes) => {
                assert_eq!(
                    bytes,
                    hproto::encode_json(hproto::SIGNAL, pty_id, &hproto::HolderSignal { signal })
                );
                Poll::Ready(())
            }
            Err(mpsc::TryRecvError::Empty) => Poll::Pending,
            Err(err) => panic!("fake Holder disconnected: {err}"),
        }
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn kill_pty_sends_hangup_first_and_stops_when_child_exits() {
    let (core, holder) = core();
    let pty_id = spawn(&core, &holder, 1, false).await;
    let (sub, channel) = inbox(&core);
    spend_credit(&sub, channel, INITIAL_CREDIT);
    core.session_send(message()).unwrap();
    let mut kill = std::pin::pin!(kill_with_test_timeouts(&core, pty_id));
    expect_kill_signal(kill.as_mut(), &holder, pty_id, crate::pty::HANGUP).await;
    let reason: CloseReason =
        serde_json::from_slice(&frame(&sub, channel, FrameKind::Close)).unwrap();
    assert_eq!(
        reason,
        CloseReason::Killed {
            signal: Some(crate::pty::HANGUP)
        }
    );
    assert!(core.session_send(message()).is_err());
    core.handle_exited(
        pty_id,
        hproto::HolderExit {
            code: Some(42),
            signal: None,
        },
    );
    assert_eq!(
        kill.await.unwrap(),
        PtyKillResult {
            exit_code: Some(42),
            signal: None,
        }
    );
    assert_eq!(
        holder.try_recv().unwrap(),
        hproto::encode_frame(hproto::RELEASE, pty_id, &[])
    );
    assert!(holder.try_recv().is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn kill_pty_escalates_hangup_to_term_and_stops_on_term_exit() {
    let (core, holder) = core();
    let pty_id = spawn(&core, &holder, 1, false).await;
    let mut kill = std::pin::pin!(kill_with_test_timeouts(&core, pty_id));
    expect_kill_signal(kill.as_mut(), &holder, pty_id, crate::pty::HANGUP).await;
    expect_kill_signal(kill.as_mut(), &holder, pty_id, crate::pty::TERMINATE).await;
    core.handle_exited(
        pty_id,
        hproto::HolderExit {
            code: Some(0),
            signal: None,
        },
    );
    assert_eq!(
        kill.await.unwrap(),
        PtyKillResult {
            exit_code: Some(0),
            signal: None,
        }
    );
    assert_eq!(
        holder.try_recv().unwrap(),
        hproto::encode_frame(hproto::RELEASE, pty_id, &[])
    );
    assert!(holder.try_recv().is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn kill_pty_escalates_hangup_term_to_kill_and_errors_on_reap_timeout() {
    let (core, holder) = core();
    let pty_id = spawn(&core, &holder, 1, false).await;
    let mut kill = std::pin::pin!(kill_with_test_timeouts(&core, pty_id));
    expect_kill_signal(kill.as_mut(), &holder, pty_id, crate::pty::HANGUP).await;
    expect_kill_signal(kill.as_mut(), &holder, pty_id, crate::pty::TERMINATE).await;
    expect_kill_signal(kill.as_mut(), &holder, pty_id, crate::pty::KILL).await;
    let err = kill.await.unwrap_err();
    assert_eq!(err.data.kind, ErrorKind::Unavailable);
    assert_eq!(err.message, "timed out waiting for PTY child reap");
    assert!(holder.try_recv().is_err());
}

#[tokio::test]
async fn kill_pty_returns_unavailable_if_holder_disconnects_before_escalation() {
    let (core, holder) = core();
    let pty_id = spawn(&core, &holder, 1, false).await;
    let mut kill = std::pin::pin!(kill_with_test_timeouts(&core, pty_id));
    #[cfg(unix)]
    let initial = crate::pty::HANGUP;
    #[cfg(not(unix))]
    let initial = crate::pty::TERMINATE;
    expect_kill_signal(kill.as_mut(), &holder, pty_id, initial).await;
    core.handle_holder_disconnect();
    let err = poll_fn(|cx| {
        let Poll::Ready(result) = kill.as_mut().poll(cx) else {
            panic!("kill did not wake on Holder disconnect");
        };
        Poll::Ready(result.unwrap_err())
    })
    .await;
    assert_eq!(err.data.kind, ErrorKind::Unavailable);
    assert_eq!(err.message, "holder disconnected during kill");
    assert!(holder.try_recv().is_err());
}
