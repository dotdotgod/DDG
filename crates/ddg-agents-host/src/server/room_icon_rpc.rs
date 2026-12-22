//! Room icon requests use a separate, bounded output queue. A permit covers
//! admission, detached workers, and the full write, not just the RPC handler.

use super::{ClientSession, admin};
use crate::host_service::HostService;
use ddg_agents_proto::frame::{CONTROL_CHANNEL, FrameKind, encode_frame};
use ddg_agents_proto::host::{
    MAX_CATALOG_BYTES, MAX_ROOM_ICON_B64_BYTES, RoomIconGetParams, RoomIconPatch, RoomUpdateParams,
};
use ddg_agents_proto::rpc::{ErrorKind, Request, Response, RpcError};
use serde_json::{Value, json};
use std::{
    future::Future,
    io,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, OwnedRwLockReadGuard, OwnedSemaphorePermit, mpsc, oneshot};

#[cfg(all(test, unix))]
mod tests;

const TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_LIMIT: usize = MAX_ROOM_ICON_B64_BYTES + 8192;
const RESPONSE_LIMIT: usize = MAX_CATALOG_BYTES + 8192;
pub(super) const ICON_OUTPUT_SLOTS: usize = 16;

pub(super) struct IconOutput {
    id: Value,
    frame: Vec<u8>,
    permit: Option<Arc<IconPermit>>,
    done: Option<oneshot::Sender<()>>,
    operator_only: bool,
}

struct IconPermit {
    _op: OwnedSemaphorePermit,
    _write: Option<OwnedSemaphorePermit>,
}

type IconWork = (Arc<IconPermit>, Arc<OwnedRwLockReadGuard<()>>);

fn authorized(session: &ClientSession) -> Result<(), RpcError> {
    if session.token_seen.load(Ordering::Acquire) || session.relay_seen.load(Ordering::Acquire) {
        Err(RpcError::permission_denied(
            "room icons require an operator connection",
        ))
    } else if !session.live() {
        Err(RpcError::new(
            ErrorKind::Unavailable,
            "client disconnected",
            None,
        ))
    } else {
        Ok(())
    }
}

pub(super) fn is_icon_method(method: &str) -> bool {
    matches!(method, "host.room_update" | "host.room_icon_get")
}

pub(super) fn response_id(id: &Value) -> Value {
    if matches!(id, Value::Number(_) | Value::Null) || id.as_str().is_some_and(|id| id.len() <= 256)
    {
        id.clone()
    } else {
        Value::Null
    }
}

fn timed_out() -> RpcError {
    RpcError::new(ErrorKind::Unavailable, "room icon request timed out", None)
}

fn frame(resp: &Response) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(resp)?;
    if bytes.len() > RESPONSE_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "room icon response too large",
        ));
    }
    encode_frame(CONTROL_CHANNEL, FrameKind::Data, &bytes).map_err(io::Error::other)
}

pub(super) async fn write_icon_reply(
    session: &ClientSession,
    writer: &mut (impl AsyncWrite + Unpin),
    reply: IconOutput,
) -> io::Result<()> {
    let IconOutput {
        id,
        frame: bytes,
        permit: _permit,
        done: _done,
        operator_only,
    } = reply;
    let revoked = session.operator_revoked.notified();
    let relay = session.icon_relay_revoked.notified();
    let write = async {
        if !operator_only {
            writer.write_all(&bytes).await
        } else if let Err(error) = authorized(session) {
            writer.write_all(&frame(&Response::err(id, error))?).await
        } else {
            tokio::select! {
                biased;
                // A partial frame cannot be replaced by a denial. Close instead.
                _ = revoked => Err(io::Error::new(io::ErrorKind::PermissionDenied, "operator revoked")),
                _ = relay => Err(io::Error::new(io::ErrorKind::PermissionDenied, "operator revoked")),
                result = writer.write_all(&bytes) => result,
            }
        }
    };
    tokio::time::timeout(TIMEOUT, write).await?
}

pub(super) fn start_icon_rpc(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    req: Request,
    len: usize,
    tx: &mpsc::Sender<IconOutput>,
    output_failed: &Arc<Notify>,
    jobs: &mut tokio::task::JoinSet<()>,
) {
    let admit = || {
        authorized(session)?;
        if len > REQUEST_LIMIT {
            return Err(RpcError::invalid_params("room icon request too large"));
        }
        let busy = |_| RpcError::room_icon_busy("too many concurrent room icon requests");
        let op = host.icon_ops.clone().try_acquire_owned().map_err(busy)?;
        let write = if req.method == "host.room_update" {
            Some(host.icon_writes.clone().try_acquire_owned().map_err(busy)?)
        } else {
            None
        };
        let gate = host
            .reload_gate
            .clone()
            .try_read_owned()
            .map_err(|_| admin::draining())?;
        Ok((
            Arc::new(IconPermit {
                _op: op,
                _write: write,
            }),
            Arc::new(gate),
        ))
    };
    let id = response_id(&req.id);
    let work = if req.id == id {
        admit()
    } else {
        Err(RpcError::invalid_params("invalid room icon request ID"))
    };
    let tx = tx.clone();
    let output_failed = output_failed.clone();
    let send = move |result: Result<Value, RpcError>, permit: Option<Arc<IconPermit>>| {
        let operator_only = permit.is_some();
        let response = match result {
            Ok(value) => Response::ok(id.clone(), value),
            Err(error) => Response::err(id.clone(), error),
        };
        let (done, finished) = if permit.is_some() {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        if !frame(&response).is_ok_and(|frame| {
            tx.try_send(IconOutput {
                id,
                frame,
                permit,
                done,
                operator_only,
            })
            .is_ok()
        }) {
            output_failed.notify_one();
        } else if let Some(finished) = finished {
            // A stalled ordinary frame must not pin queued icon permits indefinitely.
            tokio::spawn(expire_output(
                finished,
                Instant::now() + TIMEOUT,
                output_failed,
            ));
        }
    };
    match work {
        Ok(work) => {
            let host = host.clone();
            let task_session = session.clone();
            let deadline = Instant::now() + TIMEOUT;
            session.spawn_rpc(jobs, async move {
                let session = task_session;
                let result = until_revoked_or_timeout(
                    &session,
                    deadline,
                    run(&host, &req.method, req.params, &work, || {
                        check(&session, deadline)
                    }),
                )
                .await;
                send(result, Some(work.0));
            });
        }
        Err(error) => send(Err(error), None),
    }
}

async fn expire_output(done: oneshot::Receiver<()>, deadline: Instant, failed: Arc<Notify>) {
    if tokio::time::timeout_at(deadline.into(), done)
        .await
        .is_err()
    {
        failed.notify_one();
    }
}

fn check(session: &ClientSession, deadline: Instant) -> Result<(), RpcError> {
    authorized(session)?;
    if Instant::now() >= deadline {
        Err(timed_out())
    } else {
        Ok(())
    }
}

async fn until_revoked_or_timeout<T>(
    session: &ClientSession,
    deadline: Instant,
    work: impl Future<Output = Result<T, RpcError>>,
) -> Result<T, RpcError> {
    let revoked = session.operator_revoked.notified();
    let relay = session.icon_relay_revoked.notified();
    check(session, deadline)?;
    tokio::select! {
        biased;
        _ = revoked => authorized(session).and(Err(timed_out())),
        _ = relay => authorized(session).and(Err(timed_out())),
        _ = tokio::time::sleep_until(deadline.into()) => Err(timed_out()),
        result = work => authorized(session).and(result),
    }
}

async fn blocking<T: Send + 'static>(
    work: &IconWork,
    task: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    let work = work.clone();
    // Joining may be cancelled, but the worker and its staged files still own
    // the lease until they are completely done.
    tokio::task::spawn_blocking(move || (task(), work))
        .await
        .map(|(result, _work)| result)
        .map_err(|_| RpcError::new(ErrorKind::Unavailable, "room icon worker failed", None))?
}

async fn run(
    host: &Arc<HostService>,
    method: &str,
    params: Value,
    work: &IconWork,
    check: impl Fn() -> Result<(), RpcError>,
) -> Result<Value, RpcError> {
    let invalid = |_| RpcError::invalid_params("invalid room icon parameters");
    if method == "host.room_update" {
        let params = Arc::new(serde_json::from_value::<RoomUpdateParams>(params).map_err(invalid)?);
        // Both admitted writes can make progress, but only one PNG may occupy
        // the store's temporary 65th slot, including after cancellation.
        let blob_stage = if matches!(params.icon, Some(RoomIconPatch::Set { .. })) {
            Some(Arc::new(host.icon_blob_stage.clone().lock_owned().await))
        } else {
            None
        };
        loop {
            check()?;
            let plan = host.plan_room_update(&params.room_id)?;
            let server = host.clone();
            let patch = params.clone();
            let lease = blob_stage.clone();
            let (staged, _lease) = blocking(work, move || {
                Ok((server.stage_room_update(plan, &patch)?, lease))
            })
            .await?;
            if let Some(result) = host.finish_room_update(staged, &check)? {
                return Ok(json!(result));
            }
        }
    }
    let params = serde_json::from_value::<RoomIconGetParams>(params).map_err(invalid)?;
    let icon = host.room_icon_meta(&params)?;
    let server = host.clone();
    let result = blocking(work, move || server.room_icon_read(icon)).await?;
    check()?;
    host.room_icon_meta(&params)?;
    Ok(json!(result))
}
