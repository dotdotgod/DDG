//! One-shot cooperative adapter over host.sock; never opens a UDP socket.
//! First send host.service_datagram_register with {sessionToken} as NDJSON. After
//! the serviceId reply, wait for byte 1 (approved Open), then exchange u16 BE
//! length-prefixed payloads through this connection. EOF ends the registration.
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{self, Instant};

use crate::{
    host_service::{
        HostService,
        service_registry::{ApprovedService, ServiceId},
    },
    quic_service::{reject, reply},
};
use serde_json::json;

const MAX_DATAGRAM: usize = 65_507;

#[cfg(unix)]
pub(super) const REGISTER_METHOD: &str = "host.service_datagram_register";

#[cfg(unix)]
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Params {
    session_token: String,
}

#[cfg(unix)]
pub(super) fn authenticate_peer(
    peer: &ddg_agents_os::ipc::PeerCred,
) -> Option<crate::host_service::service_registry::AdapterPeer> {
    if !ddg_agents_os::ipc::peer_is_current_user(peer) {
        return None;
    }
    crate::host_service::service_registry::AdapterPeer::from_pid(peer.pid?)
}

#[cfg(unix)]
pub(super) async fn register(
    host: &HostService,
    peer: Option<crate::host_service::service_registry::AdapterPeer>,
    request: ddg_agents_proto::rpc::Request,
    mut reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    use ddg_agents_proto::rpc::{Response, RpcError};
    let registration = time::timeout(crate::quic_listener::SETUP_TIMEOUT, async {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        if request.jsonrpc != "2.0" || !(request.id.is_string() || request.id.is_number()) {
            return Err(denied());
        }
        let params: Params = serde_json::from_value(request.params).map_err(|_| denied())?;
        host.register_service_adapter(&params.session_token, peer.ok_or_else(denied)?)
            .await
    })
    .await;
    let (response, registration) = match registration {
        Ok(Ok(registration)) => (
            Response::ok(request.id, json!({"serviceId": registration.id})),
            Some(registration),
        ),
        _ => (
            Response::err(
                request.id,
                RpcError::new(
                    ddg_agents_proto::rpc::ErrorKind::PermissionDenied,
                    "Service adapter registration denied",
                    None,
                ),
            ),
            None,
        ),
    };
    let line = serde_json::to_string(&response).map_err(io::Error::other)? + "\n";
    time::timeout(
        crate::quic_listener::SETUP_TIMEOUT,
        writer.write_all(line.as_bytes()),
    )
    .await??;
    let Some(mut registration) = registration else {
        return Ok(());
    };
    let observe = registration.observe_peer();
    let work = async {
        let (mut pipe, consent, mut connected, ready) = tokio::select! {
            biased;
            _ = registration.live.changed() => return Ok(()),
            // Neither pre-open payload nor a disconnected adapter can survive registration.
            _ = reader.read_u8() => return Ok(()),
            result = &mut registration.open => result.map_err(io::Error::other)?,
        };
        let (mut incoming, mut outgoing) = tokio::io::split(&mut pipe);
        let relay_work = registration.relay_fenced(&consent, async {
            time::timeout(crate::quic_listener::SETUP_TIMEOUT, writer.write_u8(1)).await??;
            ready
                .send(())
                .map_err(|_| io::ErrorKind::ConnectionAborted)?;
            tokio::select! {
                result = relay(&mut reader, &mut outgoing) => result,
                result = relay(&mut incoming, &mut writer) => result,
            }
        });
        tokio::select! {
            biased;
            _ = connected.changed() => Ok(()),
            result = relay_work => result,
        }
    };
    tokio::pin!(work);
    // Drop revokes the ID. Even if another process inherited the FD, losing
    // the authenticated peer's lineage ends both sides of the link.
    tokio::select! {
        biased;
        result = observe => result,
        result = &mut work => result,
    }
}

pub(crate) async fn open(
    host: &HostService,
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    id: &ServiceId,
    approval: &ApprovedService,
    deadline: Instant,
) -> io::Result<()> {
    let (mut pipe, adapter) = tokio::io::duplex(8192);
    let (ready, opened) = tokio::sync::oneshot::channel();
    let (_connection, connected) = tokio::sync::watch::channel(());
    let setup = async {
        host.claim_service_adapter(id, approval, adapter, connected, ready)?;
        approval
            .fenced(async {
                opened
                    .await
                    .map_err(|_| io::ErrorKind::ConnectionAborted.into())
            })
            .await
    };
    if let Err(error) = time::timeout_at(deadline, setup).await? {
        return time::timeout_at(deadline, reject(stream, error)).await?;
    }
    time::timeout_at(
        deadline,
        approval.fenced(reply(stream, &json!({"ok": true}))),
    )
    .await??;
    let (mut client_read, mut client_write) = tokio::io::split(stream);
    let (mut adapter_read, mut adapter_write) = tokio::io::split(&mut pipe);
    time::timeout(
        crate::quic_service::MAX_TUNNEL_TIME,
        approval.fenced(async {
            tokio::select! {
                result = relay(&mut client_read, &mut adapter_write) => result,
                result = relay(&mut adapter_read, &mut client_write) => result,
            }
        }),
    )
    .await?
}

async fn relay(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    loop {
        let len = match reader.read_u8().await {
            Ok(high) => u16::from_be_bytes([high, reader.read_u8().await?]),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        };
        if usize::from(len) > MAX_DATAGRAM {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut payload = vec![0; usize::from(len)];
        reader.read_exact(&mut payload).await?;
        writer.write_u16(len).await?;
        writer.write_all(&payload).await?;
    }
}
