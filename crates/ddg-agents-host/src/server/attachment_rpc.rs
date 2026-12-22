use super::{ClientSession, admin, is_plugin_peer, response_id};
use crate::{
    host_service::{
        HostService,
        attachment_lifecycle::list,
        attachments::{UploadOwner, denied},
    },
    term_conn::TermConn,
};
use ddg_agents_proto::{
    frame::{CONTROL_CHANNEL, FrameKind, encode_frame},
    host::*,
    rpc::{ErrorKind, Request, Response, RpcError},
    terminal::*,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    io,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{Notify, OwnedSemaphorePermit, mpsc},
};

#[cfg(all(unix, test))]
#[path = "../host_service/attachment_rpc_tests.rs"]
mod tests;

const FENCE_TIMEOUT: Duration = Duration::from_millis(LEASE_FENCE_TTL_MS);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
static VALIDATORS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_ATTACHMENT_UPLOADS_PER_HOST);

pub(super) fn is_method(method: &str) -> bool {
    matches!(
        method,
        "host.attachment_stage_begin"
            | "host.attachment_stage_chunk"
            | "host.attachment_stage_commit"
            | "host.attachment_stage_abort"
    )
}

// Only the authenticated QUIC listener can supply a grant in place of OS credentials.
fn operator(host: &HostService, session: &ClientSession) -> Result<Option<u32>, RpcError> {
    check_flags(session)?;
    if session.quic.is_some() && session.peer.is_none() {
        return Ok(None);
    }
    if is_plugin_peer(host, session) {
        return Err(denied());
    }
    Ok(Some(attachment_peer(session)?))
}

pub(super) fn plain_rejection(host: &HostService, session: &ClientSession) -> ReplyResult {
    operator(host, session)?;
    Err(RpcError::invalid_params(
        "attachment RPCs require framed mode",
    ))
}

fn attachment_peer(session: &ClientSession) -> Result<u32, RpcError> {
    session.peer.as_ref()
        .filter(|peer| ddg_agents_os::ipc::peer_is_current_user(peer))
        .and_then(|peer| peer.pid)
        .ok_or_else(denied)
}

async fn check_peer(
    host: &HostService,
    session: &ClientSession,
    term: &TermConn,
) -> Result<PtyListResult, RpcError> {
    let local_pid = operator(host, session)?;
    let live = list(term).await.map_err(|_| denied())?;
    if local_pid.is_some_and(|pid| live.ptys.iter().any(|p| p.pid == pid)) {
        return Err(denied());
    }
    operator(host, session)?;
    Ok(live)
}

pub(super) async fn available(host: &HostService, session: &ClientSession) -> bool {
    // Check the control link first so older Cores do not incur a per-client dial.
    operator(host, session).is_ok()
        && host.term().is_ok_and(|t| host.attachment_link(&t))
        && tokio::time::timeout(Duration::from_secs(2), session.ensure_term(host))
            .await
            .is_ok_and(|link| link.is_ok_and(|link| host.attachment_link(&link)))
        && operator(host, session).is_ok()
}

type ReplyResult = Result<Value, RpcError>;
pub(super) struct Reply {
    id: Value,
    result: ReplyResult,
    _permit: Option<OwnedSemaphorePermit>,
}

pub(super) fn start(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    req: Request,
    len: usize,
    out: &mpsc::Sender<Reply>,
    failed: &Arc<Notify>,
    work: &mut tokio::task::JoinSet<()>,
) {
    let id = response_id(&req.id);
    let admission = (|| {
        operator(host, session)?;
        if id != req.id || len > ATTACHMENT_CHUNK_MAX_B64_BYTES + 8192 {
            return Err(RpcError::invalid_params(
                "invalid attachment request ID or size",
            ));
        }
        session
            .attachment_rpc
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                RpcError::new(
                    ErrorKind::Conflict,
                    "attachment request already in flight",
                    None,
                )
            })
    })();
    let (host, session, out, failed) = (host.clone(), session.clone(), out.clone(), failed.clone());
    let permit = match admission {
        Ok(permit) => permit,
        Err(error) => {
            if out
                .try_send(Reply {
                    id,
                    result: Err(error),
                    _permit: None,
                })
                .is_err()
            {
                failed.notify_one();
            }
            return;
        }
    };
    let task_session = session.clone();
    session.spawn_rpc(work, async move {
        let session = task_session;
        let revoked = session.operator_revoked.notified();
        let result = async {
            let _gate = host.reload_gate.try_read().map_err(|_| admin::draining())?;
            operator(&host, &session)?;
            tokio::select! {
                biased;
                _ = revoked => Err(denied()),
                result = run(&host, &session, req) => result,
            }
        }
        .await;
        if out
            .try_send(Reply {
                id,
                result,
                _permit: Some(permit),
            })
            .is_err()
        {
            failed.notify_one();
        }
    });
}

pub(super) async fn write_reply(
    host: &HostService,
    session: &ClientSession,
    writer: &mut (impl AsyncWrite + Unpin),
    reply: Reply,
) -> io::Result<()> {
    let Reply {
        id,
        result,
        _permit,
    } = reply;
    let revoked = session.operator_revoked.notified();
    let result = operator(host, session).and(result);
    let response = match result {
        Ok(result) => Response::ok(id, result),
        Err(error) => Response::err(id, error),
    };
    let frame = encode_frame(
        CONTROL_CHANNEL,
        FrameKind::Data,
        &serde_json::to_vec(&response)?,
    )
    .map_err(io::Error::other)?;
    tokio::time::timeout(WRITE_TIMEOUT, async {
        tokio::select! {
            biased;
            _ = revoked => Err(io::ErrorKind::PermissionDenied.into()), // partial frame: close
            result = writer.write_all(&frame) => result,
        }
    })
    .await?
}

fn params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("invalid attachment parameters"))
}

// A dropped RPC future must clean up (e.g. revocation during a fence RPC).
struct Pending<'a> {
    host: &'a HostService,
    id: &'a str,
    armed: bool,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Some(store) = self.host.attachments.lock().as_mut()
        {
            store.abort_if_present(self.id);
        }
    }
}

async fn run(host: &Arc<HostService>, session: &ClientSession, req: Request) -> ReplyResult {
    let operator_id = session.conn_id;
    let term = session.term.lock().await.clone().ok_or_else(denied)?;
    match req.method.as_str() {
        "host.attachment_stage_begin" => {
            let p: AttachmentStageBeginParams = params(req.params)?;
            p.validate()?;
            if !host.attachment_link(&term) {
                return Err(denied());
            }
            let owner = UploadOwner {
                operator: operator_id,
                term,
                session: p.session_id,
                generation: p.run_generation,
                pty: p.pty_id,
                epoch: p.control_epoch,
                correlation: p.client_request_id,
            };
            let live = check_peer(host, session, &owner.term).await?;
            if !live.ptys.iter().any(|p| owner.matches_pty(p)) {
                return Err(denied());
            }
            let link = session.term.lock().await;
            check_link(session, &link, &owner.term)?;
            Ok(json!(host.with_attachment_target(&owner, |store| {
                check_flags(session)?;
                store.begin(owner.clone(), p.items)
            })?))
        }
        "host.attachment_stage_chunk" => {
            let p: AttachmentStageChunkParams = params(req.params)?;
            let owner = owner(host, &p.upload_id, operator_id)?;
            let id = p.upload_id.clone();
            let mut cleanup = Pending {
                host,
                id: &id,
                armed: true,
            };
            if !Arc::ptr_eq(&term, &owner.term) || !host.attachment_link(&term) {
                return Err(denied());
            }
            let live = check_peer(host, session, &owner.term).await?;
            if !live.ptys.iter().any(|p| owner.matches_pty(p)) {
                return Err(denied());
            }
            let link = session.term.lock().await;
            check_link(session, &link, &owner.term)?;
            host.with_attachment_target(&owner, |store| {
                check_flags(session)?;
                // Shape/offset errors don't consume an otherwise authorized upload.
                cleanup.armed = false;
                Ok(json!(store.append(p, operator_id)?))
            })
        }
        "host.attachment_stage_commit" => {
            let p: AttachmentStageCommitParams = params(req.params)?;
            p.validate()?;
            let owner = owner(host, &p.upload_id, operator_id)?;
            let _cleanup = Pending {
                host,
                id: &p.upload_id,
                armed: true,
            };
            if owner.session != p.session_id
                || owner.generation != p.run_generation
                || owner.pty != p.pty_id
                || owner.epoch != p.control_epoch
            {
                return Err(denied());
            }
            if !Arc::ptr_eq(&term, &owner.term) || !host.attachment_link(&term) {
                return Err(denied());
            }
            check_peer(host, session, &owner.term).await?;
            // Once sealed, no further writer can append. A worker retains its
            // permit even if revocation drops the RPC waiting for its result.
            let validation = VALIDATORS.acquire().await.map_err(|_| denied())?;
            let sealed = host
                .attachments
                .lock()
                .as_mut()
                .ok_or_else(denied)?
                .seal(&p.upload_id, operator_id)?;
            tokio::task::spawn_blocking(move || {
                let _validation = validation;
                sealed.into_iter().try_for_each(|item| item.validate())
            })
            .await
            .map_err(|_| denied())??;
            let _in_flight = host.attachment_commit(&owner)?;
            let link = session.term.lock().await;
            check_link(session, &link, &owner.term)?;
            approve(&owner).await?;
            Ok(json!(host.with_attachment_target(&owner, |store| {
                check_flags(session)?;
                store.publish(&p.upload_id)
            })?))
        }
        "host.attachment_stage_abort" => {
            let p: AttachmentStageAbortParams = params(req.params)?;
            let owner = owner(host, &p.upload_id, operator_id)?;
            check_peer(host, session, &term).await?;
            let mut store = host.attachments.lock();
            let store = store.as_mut().ok_or_else(denied)?;
            check_flags(session)?;
            store.owner(&p.upload_id, owner.operator)?;
            store.remove(&p.upload_id);
            Ok(json!(AttachmentStageAbortResult { aborted: true }))
        }
        _ => unreachable!("attachment method dispatched explicitly"),
    }
}

fn owner(host: &HostService, id: &str, operator: u64) -> Result<UploadOwner, RpcError> {
    validate_attachment_upload_id(id)?;
    host.attachments
        .lock()
        .as_ref()
        .ok_or_else(denied)?
        .owner(id, operator)
}

fn check_flags(session: &ClientSession) -> Result<(), RpcError> {
    if !session.live()
        || session.token_seen.load(Ordering::Acquire)
        || session.relay_seen.load(Ordering::Acquire)
    {
        Err(denied())
    } else {
        Ok(())
    }
}
fn check_link(
    session: &ClientSession,
    current: &Option<Arc<TermConn>>,
    original: &Arc<TermConn>,
) -> Result<(), RpcError> {
    check_flags(session)?;
    if current
        .as_ref()
        .is_some_and(|term| Arc::ptr_eq(term, original))
        && original.is_alive()
    {
        Ok(())
    } else {
        Err(denied())
    }
}

async fn approve(owner: &UploadOwner) -> Result<(), RpcError> {
    let result = tokio::time::timeout(FENCE_TIMEOUT, async {
        let fence: PtyLeaseFenceAcquireResult = owner
            .term
            .call(
                "pty.lease_fence_acquire",
                json!(PtyLeaseFenceAcquireParams {
                    pty_id: owner.pty,
                    session_id: owner.session.clone(),
                    run_generation: owner.generation,
                    conn_id: owner.term.hello.conn_id,
                    expect_epoch: owner.epoch,
                    ttl_ms: LEASE_FENCE_TTL_MS,
                }),
            )
            .await?;
        if fence.boot_generation != owner.term.hello.boot_generation {
            return Err(denied());
        }
        let result: PtyLeaseFenceCommitAndReleaseResult = owner
            .term
            .call(
                "pty.lease_fence_commit_and_release",
                json!(PtyLeaseFenceCommitAndReleaseParams {
                    fence_id: fence.fence_id,
                }),
            )
            .await?;
        if result.committed {
            Ok(())
        } else {
            Err(denied())
        }
    })
    .await;
    result.map_err(|_| denied())?.map_err(|_| denied())
}
