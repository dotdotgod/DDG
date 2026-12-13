use ddg_agents_cloud::{
    ApiCode, Error,
    client::Client,
    control::{HostControl, Pause},
    enrollment::{ExchangeOutcome, Host, HostMetadata, LocalEnrollment},
    origin::Origin,
    store::Store,
};
use ddg_agents_proto::rpc::{ErrorKind, RpcError};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, timeout},
};
use uuid::Uuid;

type Reply = Result<Value, RpcError>;
struct Command {
    origin: Origin,
    method: String,
    params: Value,
    reply: oneshot::Sender<Reply>,
    operation: ddg_agents_cloud::control::Operation,
}

pub struct CloudManager {
    control: HostControl,
    tx: mpsc::Sender<Command>,
}

#[derive(Default)]
struct Entry {
    state: Option<&'static str>,
    due: Option<Instant>,
    failures: u32,
}

impl CloudManager {
    pub fn start(host_id: String, state_dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel(8);
        let control = HostControl::default();
        tokio::spawn(worker(host_id, state_dir, control.clone(), rx));
        Self { control, tx }
    }

    pub async fn pause(&self) -> Result<Pause, RpcError> {
        drain(&self.control).await
    }

    pub async fn request(&self, method: &str, params: &Value) -> Reply {
        let origin = params["cloudOrigin"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("cloudOrigin required"))?;
        let origin = Origin::parse(origin).map_err(cloud_error)?;
        let operation = self
            .control
            .operation()
            .ok_or_else(crate::admin::draining)?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .try_send(Command {
                origin,
                method: method.into(),
                params: params.clone(),
                reply,
                operation,
            })
            .map_err(|_| crate::admin::draining())?;
        rx.await.map_err(|_| crate::admin::draining())?
    }
}

async fn drain(control: &HostControl) -> Result<Pause, RpcError> {
    let paused = control.pause();
    timeout(Duration::from_millis(1500), paused.wait_for_writes())
        .await
        .map_err(|_| {
            RpcError::with_code(
                ErrorKind::Unavailable,
                "cloud_store_write_in_progress",
                "Cloud credential write has not drained",
                None,
            )
        })?;
    Ok(paused)
}

// Only non-secret origin pointers are recorded here, so restart can find keyring records.
fn origin_files(dir: &std::path::Path) -> Vec<Origin> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|f| {
            if f.path().extension().is_some() {
                return None;
            }
            let value = std::fs::read_to_string(f.path()).ok()?;
            Origin::parse(&value).ok()
        })
        .collect()
}

fn persist_origin(dir: &std::path::Path, origin: &Origin) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(origin.key());
    if std::fs::read_to_string(&path).is_ok_and(|value| value == origin.as_str()) {
        return Ok(());
    }
    let staged = path.with_extension("tmp");
    use std::io::Write;
    let mut file = std::fs::File::create(&staged)?;
    file.write_all(origin.as_str().as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&staged, path)?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

async fn worker(
    host_id: String,
    state_dir: PathBuf,
    control: HostControl,
    mut rx: mpsc::Receiver<Command>,
) {
    let dir = state_dir.join("cloud-origins");
    let mut entries: HashMap<_, _> = origin_files(&dir)
        .into_iter()
        .map(|origin| {
            (
                origin,
                Entry {
                    due: Some(Instant::now()),
                    ..Entry::default()
                },
            )
        })
        .collect();
    loop {
        let tick = entries
            .iter()
            .filter_map(|(o, e)| Some((e.due?, o.clone())))
            .min_by_key(|(due, _)| *due);
        let command = tokio::select! {
            cmd = rx.recv() => match cmd { Some(cmd) => Some(cmd), None => return },
            _ = async { if let Some((due, _)) = &tick { tokio::time::sleep_until(*due).await } else { std::future::pending().await } } => None,
        };
        let origin = command
            .as_ref()
            .map(|c| c.origin.clone())
            .unwrap_or_else(|| tick.unwrap().1);
        let entry = entries.entry(origin.clone()).or_default();
        let operation = match &command {
            Some(cmd) => (cmd.operation.is_current() && !cmd.reply.is_closed())
                .then(|| cmd.operation.clone()),
            None => control.operation(),
        };
        let Some(op) = operation else {
            if let Some(command) = command {
                let _ = command.reply.send(Err(crate::admin::draining()));
            } else {
                entry.due = Some(Instant::now() + Duration::from_millis(200));
            }
            continue;
        };
        let method = command.as_ref().map_or("tick", |c| c.method.as_str());
        let params = command.as_ref().map_or(&Value::Null, |c| &c.params);
        // Snapshot results are published only while this operation's epoch is current.
        let mut next = Entry {
            state: entry.state,
            due: entry.due,
            failures: entry.failures,
        };
        let result = async {
            let store = op
                .cancellable(Store::platform(state_dir.clone()))
                .await
                .map_err(cloud_error)?;
            let host = Host::new(
                Client::new(origin.clone()).map_err(cloud_error)?,
                store,
                &host_id,
            )
            .map_err(cloud_error)?
            .controlled(op.clone());
            if method == "cloud.enroll_begin" {
                let (dir, origin) = (dir.clone(), origin.clone());
                op.store_write(move || {
                    persist_origin(&dir, &origin)
                        .map_err(|_| ddg_agents_cloud::store::StoreError::Io.into())
                })
                .await
                .map_err(cloud_error)?;
            }
            execute(&host, &host_id, &origin, method, params, &mut next).await
        }
        .await;
        if op.is_current() {
            if (method == "tick" || method == "cloud.enroll_complete")
                && result.is_err()
                && next.due.is_none_or(|due| due <= Instant::now())
                && next.state != Some("failed")
                && next.state != Some("revoked")
            {
                next.retry();
            }
            *entry = next;
        } else if command.is_none()
            || matches!(
                method,
                "cloud.enroll_complete" | "cloud.heartbeat_now" | "cloud.local_clear"
            )
        {
            entry.due = Some(Instant::now());
        }
        if let Some(command) = command {
            let _ = command.reply.send(if op.is_current() {
                result
            } else {
                Err(crate::admin::draining())
            });
        }
    }
}

impl Entry {
    fn retry(&mut self) {
        let delay = 15 << self.failures.min(3);
        self.failures = self.failures.saturating_add(1);
        self.schedule(delay);
    }
    fn schedule(&mut self, seconds: u64) {
        let mut random = [0];
        let _ = ddg_agents_proto::id::fill_csprng(&mut random);
        self.due =
            Some(Instant::now() + Duration::from_secs(seconds - 5 + u64::from(random[0] % 11)));
    }
}

fn metadata() -> HostMetadata {
    HostMetadata {
        os: Some(std::env::consts::OS.into()),
        arch: Some(std::env::consts::ARCH.into()),
        host_version: Some(env!("CARGO_PKG_VERSION").into()),
    }
}

async fn execute(
    host: &Host,
    host_id: &str,
    origin: &Origin,
    method: &str,
    params: &Value,
    entry: &mut Entry,
) -> Reply {
    if method == "cloud.enroll_begin" {
        let proof = host.prepare_enrollment().await.map_err(cloud_error)?;
        let mut result = serde_json::to_value(metadata()).unwrap();
        result["hostId"] = proof.host_id.into();
        result["exchangeChallenge"] = proof.exchange_challenge.into();
        result["enrollmentNonce"] = proof.enrollment_nonce.into();
        result["suggestedName"] = format!("DDG {}", std::env::consts::OS).into();
        entry.state = Some("pending_browser");
        return Ok(result);
    }
    let mut local = host.local_enrollment().await.map_err(cloud_error)?;
    let sync = params["sync"].as_bool() == Some(true);
    let exchange = if method == "cloud.enroll_complete" {
        let nonce = params["enrollmentNonce"]
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("enrollmentNonce required"))?;
        Some(
            host.finish_enrollment(uuid(params, "enrollmentId")?, nonce)
                .await,
        )
    } else if (sync || method == "tick")
        && matches!(
            local,
            Some(LocalEnrollment::PendingEnrollment {
                enrollment_id: Some(_)
            })
        )
    {
        Some(host.reconcile().await)
    } else {
        None
    };
    let exchanged = exchange.is_some();
    if let Some(exchange) = exchange {
        match exchange.map_err(cloud_error)? {
            ExchangeOutcome::Enrolled(record) => {
                entry.state = None;
                local = Some(LocalEnrollment::Enrolled(record));
            }
            ExchangeOutcome::Uncertain(_) => {
                entry.state = Some("uncertain");
                entry.retry();
            }
            ExchangeOutcome::Terminal { status, code } => {
                entry.state = Some(if code == ApiCode::MachineRevoked {
                    "revoked"
                } else {
                    "failed"
                });
                entry.due = None;
                if method == "cloud.enroll_complete" {
                    return Err(cloud_error(Error::Api { status, code }));
                }
                local = None;
            }
        }
    }
    let mut contact = None;
    if let Some(LocalEnrollment::Enrolled(r)) = &local {
        if method == "cloud.local_clear" {
            host.clear_registration(uuid(params, "machineId")?)
                .await
                .map_err(cloud_error)?;
            entry.due = None;
            entry.state = None;
            local = None;
        } else if exchanged || method == "tick" || method == "cloud.heartbeat_now" || sync {
            let periodic = exchanged || method == "tick" || method == "cloud.heartbeat_now";
            let result = if periodic {
                heartbeat(host, r.machine_id).await
            } else {
                match host.status().await {
                    Ok(status) if status.machine_id == r.machine_id => {
                        contact = Some(status);
                        Ok(())
                    }
                    Ok(_) => Err(Error::EnrollmentMismatch),
                    Err(Error::Api {
                        status: 401,
                        code: ApiCode::CredentialUnknown | ApiCode::CredentialSuperseded,
                    }) => {
                        // Status sees only the active slot; recover a durable pending rotation
                        // before treating an unknown or superseded active token as definitive.
                        heartbeat(host, r.machine_id).await
                    }
                    Err(error) => Err(error),
                }
            };
            match result {
                Ok(()) if contact.is_none() => {
                    entry.failures = 0;
                    entry.state = None;
                    entry.schedule(60);
                    local = host.local_enrollment().await.map_err(cloud_error)?;
                }
                Ok(()) => {}
                Err(Error::Api {
                    status: 401,
                    code: code @ (ApiCode::MachineRevoked | ApiCode::CredentialUnknown),
                }) => {
                    host.clear_registration(r.machine_id)
                        .await
                        .map_err(cloud_error)?;
                    entry.state = Some(if code == ApiCode::MachineRevoked {
                        "revoked"
                    } else {
                        "detached_unknown"
                    });
                    entry.due = None;
                    local = None;
                }
                Err(Error::Api {
                    status: 401,
                    code: ApiCode::CredentialSuperseded,
                }) => {
                    entry.state = Some("credential_out_of_sync");
                    entry.due = None;
                }
                Err(error) => {
                    if periodic {
                        entry.retry();
                    }
                    if !periodic || method == "cloud.heartbeat_now" {
                        return Err(cloud_error(error));
                    }
                }
            }
        }
    } else if method == "cloud.local_clear" || method == "cloud.heartbeat_now" {
        return Err(cloud_error(Error::EnrollmentMismatch));
    } else if method == "tick" && !exchanged {
        entry.due = None;
    }
    let mut result = json!({"origin":origin.as_str(), "hostId":host_id, "contact":contact});
    match local {
        Some(LocalEnrollment::Enrolled(r)) => {
            let record = serde_json::to_value(r).unwrap();
            result
                .as_object_mut()
                .unwrap()
                .extend(record.as_object().unwrap().clone());
            result["status"] = entry.state.unwrap_or("enrolled").into();
        }
        Some(LocalEnrollment::PendingEnrollment { enrollment_id }) => {
            result["status"] = entry
                .state
                .unwrap_or(if enrollment_id.is_some() {
                    "uncertain"
                } else {
                    "pending_browser"
                })
                .into();
        }
        None => result["status"] = entry.state.unwrap_or("idle").into(),
    }
    Ok(result)
}

async fn heartbeat(host: &Host, id: Uuid) -> ddg_agents_cloud::Result<()> {
    let meta = metadata();
    // G1 tries durable pending first, dropping an expired pending and retrying active.
    let beat = host.heartbeat(id, &meta).await?;
    // The server sets this at seven days from issuance; do not use the local clock.
    if beat.rotate_credential {
        host.request_rotation(id).await?;
        host.heartbeat(id, &meta).await?;
    }
    Ok(())
}

fn uuid(params: &Value, field: &str) -> Result<Uuid, RpcError> {
    params[field]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| RpcError::invalid_params(format!("invalid {field}")))
}

fn cloud_error(error: Error) -> RpcError {
    let (kind, code) = match error {
        Error::Origin | Error::Input => (ErrorKind::InvalidParams, "invalid_cloud_input".into()),
        Error::EnrollmentExists => (ErrorKind::Conflict, "already_enrolled".into()),
        Error::EnrollmentMismatch => (ErrorKind::Conflict, "enrollment_mismatch".into()),
        Error::Api { code, .. } if code != ApiCode::Unknown => {
            (ErrorKind::Unavailable, code.to_string())
        }
        Error::Store(_) => (ErrorKind::Unavailable, "cloud_store_unavailable".into()),
        _ => (ErrorKind::Unavailable, "cloud_unavailable".into()),
    };
    RpcError::with_code(kind, code, error.to_string(), None)
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[test]
    fn heartbeat_and_retry_intervals_stay_within_jitter_bounds() {
        let mut e = Entry::default();
        e.schedule(60);
        let assert_delay = |e: &Entry, target: u64| {
            let remaining = e.due.unwrap().duration_since(Instant::now());
            assert!(remaining >= Duration::from_secs(target - 6));
            assert!(remaining <= Duration::from_secs(target + 5));
        };
        assert_delay(&e, 60);
        for target in [15, 30, 60, 120, 120] {
            e.retry();
            assert_delay(&e, target);
        }
    }

    pub(crate) fn fixture_dir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    pub(crate) async fn reply(http: &tokio::net::TcpListener, route: &str, status: &str, body: Value) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (stream, _) = timeout(Duration::from_secs(2), http.accept())
            .await
            .unwrap()
            .unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert_eq!(
            line.split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" "),
            route
        );
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        let body = body.to_string();
        stream
            .get_mut()
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn definitive_401_clears_only_enrolled_machine_and_stops_sync_and_periodic() {
        for (code, expected) in [
            ("machine_revoked", "revoked"),
            ("credential_unknown", "detached_unknown"),
        ] {
            for method in ["cloud.status", "tick"] {
                let dir = fixture_dir();
                let store = Store::fixture(dir.path().canonicalize().unwrap());
                let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let origin =
                    Origin::parse(&format!("http://{}", http.local_addr().unwrap())).unwrap();
                let host = Host::new(
                    Client::new(origin.clone()).unwrap(),
                    store.clone(),
                    "fixture-host",
                )
                .unwrap();
                let other = Host::new(Client::new(origin.clone()).unwrap(), store, "fixture-other")
                    .unwrap();
                other.prepare_enrollment().await.unwrap();
                let id = Uuid::from_u128(1);
                seed_enrollment(&host, &http, id).await;
                let mut entry = Entry {
                    due: Some(Instant::now()),
                    ..Entry::default()
                };
                let sync = json!({"sync":true});
                let (result, ()) = tokio::join!(
                    execute(&host, "fixture-host", &origin, method, &sync, &mut entry),
                    async {
                        if method == "cloud.status" {
                            reply(
                                &http,
                                "GET /v1/host/status",
                                "401 Unauthorized",
                                json!({"code":code}),
                            )
                            .await;
                        }
                        if method == "tick" || code == "credential_unknown" {
                            reply(
                                &http,
                                "POST /v1/host/heartbeat",
                                "401 Unauthorized",
                                json!({"code":code}),
                            )
                            .await;
                        }
                    },
                );
                assert_eq!(result.unwrap()["status"], expected);
                assert!(entry.due.is_none());
                assert!(host.local_enrollment().await.unwrap().is_none());
                assert!(matches!(
                    other.local_enrollment().await.unwrap(),
                    Some(LocalEnrollment::PendingEnrollment { .. })
                ));
                assert_eq!(
                    std::fs::read_dir(dir.path())
                        .unwrap()
                        .flatten()
                        .filter(|f| f.path().extension().is_some_and(|e| e == "secret"))
                        .count(),
                    1
                );
                let local = execute(
                    &host,
                    "fixture-host",
                    &origin,
                    "cloud.status",
                    &Value::Null,
                    &mut entry,
                )
                .await
                .unwrap();
                assert_eq!(local["status"], expected);
                assert!(local["machineId"].is_null());
            }
        }
    }

    pub(crate) async fn seed_enrollment(host: &Host, http: &tokio::net::TcpListener, id: Uuid) {
        let proof = host.prepare_enrollment().await.unwrap();
        let path = format!("POST /v1/host/enrollments/{id}/exchange");
        let (result, ()) = tokio::join!(
            host.finish_enrollment(id, &proof.enrollment_nonce),
            reply(
                http,
                &path,
                "201 Created",
                json!({"machineId":id,"organizationId":Uuid::nil(),"displayName":"fixture","generation":1,"heartbeatIntervalSeconds":60})
            )
        );
        assert!(matches!(result.unwrap(), ExchangeOutcome::Enrolled(_)));
    }

    #[tokio::test]
    async fn stale_clear_cannot_remove_replacement_and_superseded_status_recovers_pending_rotation()
    {
        let dir = fixture_dir();
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Origin::parse(&format!("http://{}", http.local_addr().unwrap())).unwrap();
        let control = HostControl::default();
        let base = Host::new(
            Client::new(origin.clone()).unwrap(),
            Store::fixture(dir.path().canonicalize().unwrap()),
            "fixture-host",
        )
        .unwrap();
        let old = base.clone().controlled(control.operation().unwrap());
        let old_id = Uuid::from_u128(1);
        seed_enrollment(&old, &http, old_id).await;
        drop(drain(&control).await.unwrap());
        assert!(old.clear_registration(old_id).await.is_err());
        base.clear_registration(old_id).await.unwrap();
        let new_id = Uuid::from_u128(2);
        seed_enrollment(&base, &http, new_id).await;
        assert_eq!(
            base.clear_registration(old_id).await.unwrap_err(),
            Error::EnrollmentMismatch
        );

        let beat = |rotate| json!({"serverTime":"2026-01-01T00:00:00Z","nextHeartbeatSeconds":60,"rotateCredential":rotate});
        let mut entry = Entry::default();
        let (result, ()) = tokio::join!(
            execute(
                &base,
                "fixture-host",
                &origin,
                "tick",
                &Value::Null,
                &mut entry
            ),
            async {
                reply(&http, "POST /v1/host/heartbeat", "200 OK", beat(true)).await;
                reply(&http, "POST /v1/host/credential/rotate", "200 OK", json!({"credential":"ddg_hs_fixture_next","generation":2,"confirmWithinSeconds":600})).await;
                // Simulate a lost confirmation response, leaving the pending slot durable.
                reply(
                    &http,
                    "POST /v1/host/heartbeat",
                    "503 Service Unavailable",
                    json!({}),
                )
                .await;
            },
        );
        assert_eq!(result.unwrap()["generation"], 1);
        let sync = json!({"sync":true});
        let (result, ()) = tokio::join!(
            execute(
                &base,
                "fixture-host",
                &origin,
                "cloud.status",
                &sync,
                &mut entry
            ),
            async {
                reply(
                    &http,
                    "GET /v1/host/status",
                    "401 Unauthorized",
                    json!({"code":"credential_superseded"}),
                )
                .await;
                reply(&http, "POST /v1/host/heartbeat", "200 OK", beat(false)).await;
            },
        );
        let result = result.unwrap();
        assert_eq!(result["machineId"], new_id.to_string());
        assert_eq!(result["generation"], 2);
        assert_eq!(result["status"], "enrolled");
    }

    #[tokio::test]
    async fn a_stalled_blocking_write_refuses_reload_even_if_the_waiter_drops() {
        let dir = fixture_dir();
        let (started, began) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let latch = std::sync::Mutex::new(Some((started, held)));
        let store = Store::fixture(dir.path().canonicalize().unwrap()).with_write_hook(move || {
            if let Some((started, held)) = latch.lock().unwrap().take() {
                let _ = started.send(());
                let _ = held.recv_timeout(Duration::from_secs(5));
            }
        });
        let control = HostControl::default();
        let host = Host::new(
            Client::new(Origin::parse("https://fixture.invalid").unwrap()).unwrap(),
            store,
            "fixture-host",
        )
        .unwrap();
        let old = host.clone().controlled(control.operation().unwrap());
        let task = tokio::spawn(async move { old.prepare_enrollment().await });
        timeout(Duration::from_secs(2), began)
            .await
            .unwrap()
            .unwrap();
        task.abort();
        let at = Instant::now();
        let failure = drain(&control)
            .await
            .err()
            .expect("handoff must be refused");
        assert_eq!(
            failure.data.code.as_deref(),
            Some("cloud_store_write_in_progress")
        );
        assert!(at.elapsed() < Duration::from_secs(2));
        release.send(()).unwrap();
        let paused = drain(&control).await.unwrap();
        assert!(control.operation().is_none());
        drop(paused);
        let proof = host
            .controlled(control.operation().unwrap())
            .prepare_enrollment()
            .await
            .unwrap();
        let reply = serde_json::to_string(&proof).unwrap();
        for secret in [
            "ddg_hs_",
            "ddg_op_",
            "candidateCredential",
            "codeVerifier",
            "deviceCode",
        ] {
            assert!(!reply.contains(secret));
        }
    }

    #[tokio::test]
    async fn reload_cancels_exchange_response_body_and_preserves_candidate_for_retry() {
        let dir = fixture_dir();
        let store = Store::fixture(dir.path().canonicalize().unwrap());
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Origin::parse(&format!("http://{}", http.local_addr().unwrap())).unwrap();
        let host = Host::new(Client::new(origin).unwrap(), store, "fixture-host").unwrap();
        let proof = host.prepare_enrollment().await.unwrap();
        let control = HostControl::default();
        let op = control.operation().unwrap();
        let controlled = host.clone().controlled(op.clone());
        let task = tokio::spawn(async move {
            controlled
                .finish_enrollment(Uuid::nil(), &proof.enrollment_nonce)
                .await
        });
        let (mut conn, _) = timeout(Duration::from_secs(2), http.accept())
            .await
            .unwrap()
            .unwrap();
        let mut buf = [0; 4096];
        assert_ne!(conn.read(&mut buf).await.unwrap(), 0);
        conn.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 512\r\n\r\n{")
            .await
            .unwrap();
        tokio::task::yield_now().await;
        let paused = drain(&control).await.unwrap();
        assert!(!op.is_current());
        assert!(matches!(
            timeout(Duration::from_millis(200), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            ExchangeOutcome::Uncertain(Error::Transport)
        ));
        drop(paused);
        assert!(control.operation().unwrap().is_current());
        assert!(
            matches!(host.local_enrollment().await.unwrap(), Some(LocalEnrollment::PendingEnrollment { enrollment_id: Some(id) }) if id == Uuid::nil())
        );
    }
}
