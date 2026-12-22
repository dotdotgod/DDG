use super::*;
use crate::host_service::tests::{Fixture, fixture_catalog};
use ddg_agents_proto::frame::HEADER_LEN;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

fn session() -> Arc<ClientSession> {
    Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0))
}

fn permit(host: &HostService) -> Arc<IconPermit> {
    Arc::new(IconPermit {
        _op: host.icon_ops.clone().try_acquire_owned().unwrap(),
        _write: Some(host.icon_writes.clone().try_acquire_owned().unwrap()),
    })
}

#[tokio::test]
async fn admission_is_global_and_rejects_before_dispatch() {
    let f = Fixture::new(fixture_catalog()).await;
    let (tx, mut rx) = mpsc::channel(ICON_OUTPUT_SLOTS);
    let output_full = Arc::new(Notify::new());
    let mut jobs = tokio::task::JoinSet::new();
    let response = |output: IconOutput| {
        serde_json::from_slice::<Response>(&output.frame[HEADER_LEN..]).unwrap()
    };
    for (semaphore, cap, method) in [
        (&f.host.icon_ops, 8, "host.room_icon_get"),
        (&f.host.icon_writes, 2, "host.room_update"),
    ] {
        let hold = semaphore.clone().try_acquire_many_owned(cap).unwrap();
        assert!(semaphore.clone().try_acquire_owned().is_err());
        start_icon_rpc(
            &f.host,
            &session(),
            Request::new(1, method, json!({})),
            100,
            &tx,
            &output_full,
            &mut jobs,
        );
        let error = response(rx.try_recv().unwrap()).error.unwrap();
        assert_eq!(error.data.code.as_deref(), Some("room_icon_busy"));
        drop(hold);
    }
    let marker = "do not reflect this fixture";
    let request = Request::new(
        2,
        "host.room_update",
        json!({"icon":{"op":"set","data_b64":marker}}),
    );
    start_icon_rpc(
        &f.host,
        &session(),
        request,
        REQUEST_LIMIT + 1,
        &tx,
        &output_full,
        &mut jobs,
    );
    let reply = response(rx.try_recv().unwrap());
    assert_eq!(reply.id, json!(2));
    let error = reply.error.unwrap();
    assert_eq!(error.data.kind, ErrorKind::InvalidParams);
    assert!(!error.message.contains(marker));
    assert_eq!(f.host.icon_ops.available_permits(), 8);
    assert_eq!(f.host.icon_writes.available_permits(), 2);
}

#[tokio::test]
async fn bounded_plain_input_cannot_consume_past_the_limit() {
    use crate::server::{MAX_PAYLOAD, read_plain_line};
    use tokio::io::{BufReader, repeat};

    let mut line = Vec::new();
    let mut reader = BufReader::new(repeat(b' ').take((MAX_PAYLOAD + 2) as u64));
    assert_eq!(
        read_plain_line(&mut reader, &mut line)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(line.len(), MAX_PAYLOAD + 1);
    let mut last = Vec::new();
    reader.read_to_end(&mut last).await.unwrap();
    assert_eq!(last, b" ");
}

#[tokio::test]
async fn revoked_or_closed_request_keeps_permits_until_detached_worker_finishes() {
    let f = Fixture::new(fixture_catalog()).await;
    for revoke in [true, false] {
        let session = session();
        let work = (
            permit(&f.host),
            Arc::new(f.host.reload_gate.clone().try_read_owned().unwrap()),
        );
        let (started, observe_started) = oneshot::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        let worker_session = session.clone();
        let running = tokio::spawn(async move {
            until_revoked_or_timeout(
                &worker_session,
                Instant::now() + TIMEOUT,
                blocking(&work, move || {
                    started.send(()).unwrap();
                    resumed.recv().unwrap();
                    Ok(())
                }),
            )
            .await
        });
        observe_started.await.unwrap();
        if revoke {
            session.token_seen.store(true, Ordering::Release);
        } else {
            session.closed.store(true, Ordering::Release);
        }
        session.operator_revoked.notify_waiters();
        let expected = if revoke {
            ErrorKind::PermissionDenied
        } else {
            ErrorKind::Unavailable
        };
        assert_eq!(running.await.unwrap().unwrap_err().data.kind, expected);
        assert_eq!(f.host.icon_ops.available_permits(), 7);
        assert_eq!(f.host.icon_writes.available_permits(), 1);
        resume.send(()).unwrap();
        // Gate is retained by the same detached worker result as the permits.
        let _joined = f.host.reload_gate.write().await;
        assert_eq!(f.host.icon_ops.available_permits(), 8);
        assert_eq!(f.host.icon_writes.available_permits(), 2);
    }
}

#[tokio::test]
async fn elapsed_deadline_does_not_run_the_commit_future() {
    let session = session();
    let never_commit = async { panic!("expired operation must not commit") };
    let result: Result<(), RpcError> =
        until_revoked_or_timeout(&session, Instant::now(), never_commit).await;
    assert_eq!(result.unwrap_err(), timed_out());
}

#[tokio::test]
async fn queued_output_expires_even_if_the_writer_is_busy() {
    let (done, finished) = oneshot::channel();
    let failed = Arc::new(Notify::new());
    expire_output(finished, Instant::now(), failed.clone()).await;
    tokio::time::timeout(Duration::ZERO, failed.notified())
        .await
        .unwrap();
    drop(done);
}

#[tokio::test]
async fn slow_writer_holds_admission_and_stops_on_revocation() {
    let f = Fixture::new(fixture_catalog()).await;
    let session = session();
    let (mut writer, mut reader) = tokio::io::duplex(1);
    let data = "a".repeat(MAX_ROOM_ICON_B64_BYTES);
    let bytes = frame(&Response::ok(json!(1), json!({"data_b64": data}))).unwrap();
    let reply = IconOutput {
        id: json!(1),
        frame: bytes,
        permit: Some(permit(&f.host)),
        done: None,
        operator_only: true,
    };
    let writer_session = session.clone();
    let writing =
        tokio::spawn(async move { write_icon_reply(&writer_session, &mut writer, reply).await });
    reader.read_u8().await.unwrap();
    assert_eq!(f.host.icon_ops.available_permits(), 7);
    assert_eq!(f.host.icon_writes.available_permits(), 1);
    session.token_seen.store(true, Ordering::Release);
    session.operator_revoked.notify_waiters();
    assert_eq!(
        writing.await.unwrap().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(f.host.icon_ops.available_permits(), 8);
    assert_eq!(f.host.icon_writes.available_permits(), 2);
}
