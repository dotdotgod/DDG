//! Leased, service-ID-only connections. No terminal, token or plugin RPC reaches this handler.
use std::{future::Future, io, time::Duration};

use ddg_agents_mesh::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::oneshot,
    time::{self, Instant},
};
use uuid::Uuid;

use crate::{
    host_service::{HostService, service_registry::{ParentScope, ServiceId, TCP_REFRESH_INTERVAL}},
    quic_listener::OperatorGrant,
};

pub(crate) const PREFIX: u8 = 0xFD;
const MAX_FRAME: usize = 65_536;
pub(crate) const MAX_TUNNEL_TIME: Duration = Duration::from_secs(3600);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Scope {
    parent_session_id: String,
    run_generation: u64,
    consumer_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServiceRequest {
    parent_session_id: String,
    run_generation: u64,
    consumer_id: Uuid,
    service_id: ServiceId,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    List(Scope),
    Approve(ServiceRequest),
    Revoke(ServiceRequest),
    Open(ServiceRequest),
    #[serde(rename = "openDatagram")]
    OpenDatagram(ServiceRequest),
}

impl ServiceRequest {
    fn scope(&self, host: &HostService) -> ParentScope {
        host.service_scope(self.parent_session_id.clone(), self.run_generation)
    }
}

async fn read_request(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Request> {
    let len = stream.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

pub(crate) async fn reply(stream: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}

pub(crate) async fn reject(stream: &mut (impl AsyncWrite + Unpin), error: io::Error) -> io::Result<()> {
    let code = if error.kind() == io::ErrorKind::Unsupported { "unsupported" } else { "denied" };
    reply(stream, &json!({"ok":false,"error":code})).await?;
    stream.shutdown().await
}

pub(crate) async fn serve(host: &HostService, mut stream: Stream, grant: OperatorGrant, deadline: Instant) {
    let _ = authorized(&grant, async {
        request(host, &mut stream, &grant, deadline).await?;
        time::timeout(crate::quic_listener::SETUP_TIMEOUT, stream.wait_send_ack()).await?
    }).await;
    stream.close();
}

pub(crate) async fn authorized(grant: &OperatorGrant, work: impl Future<Output = io::Result<()>>) -> io::Result<()> {
    if !grant.is_live() { return Err(io::ErrorKind::PermissionDenied.into()); }
    tokio::select! {
        biased;
        _ = grant.clone().lost() => Err(io::ErrorKind::PermissionDenied.into()),
        result = work => result,
    }
}

pub(crate) async fn request(
    host: &HostService,
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    grant: &OperatorGrant,
    deadline: Instant,
) -> io::Result<()> {
    match time::timeout_at(deadline, read_request(stream)).await?? {
        Request::List(Scope { parent_session_id, run_generation, consumer_id: _consumer }) => time::timeout_at(deadline, async {
            let scope = host.service_scope(parent_session_id, run_generation);
            let services = async { host.scan_services(&scope, true).await?; host.list_services(&scope, grant) }.await;
            match services {
                Ok(services) => reply(stream, &json!({"ok":true,"services":services})).await?,
                Err(error) => return reject(stream, error).await,
            }
            stream.shutdown().await
        }).await?,
        Request::Revoke(req) => time::timeout_at(deadline, async {
            match host.revoke_approval(&req.scope(host), grant, req.consumer_id, &req.service_id) {
                Ok(()) => reply(stream, &json!({"ok":true})).await?,
                Err(error) => return reject(stream, error).await,
            }
            stream.shutdown().await
        }).await?,
        Request::Approve(req) => {
            let scope = req.scope(host);
            let adapter = host.is_service_adapter(&scope, &req.service_id);
            let mut consent = match time::timeout_at(deadline, async {
                let permit = host.reserve_service_approval()?;
                if !adapter { host.scan_services(&scope, true).await?; }
                host.approve_service(&scope, grant, req.consumer_id, req.service_id, permit)
            }).await? {
                Ok(consent) => consent,
                Err(error) => return time::timeout_at(deadline, reject(stream, error)).await?,
            };
            time::timeout_at(deadline, consent.fenced(reply(stream, &json!({"ok":true})))).await??;
            // EOF, unexpected data, or lease loss drops only this approval.
            let mut tick = time::interval_at(Instant::now() + TCP_REFRESH_INTERVAL, TCP_REFRESH_INTERVAL);
            tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
            let observe = async {
                if adapter { std::future::pending::<()>().await; }
                loop {
                    tick.tick().await;
                    if !matches!(time::timeout(crate::quic_listener::SETUP_TIMEOUT, host.scan_services(&scope, false)).await, Ok(Ok(()))) {
                        break;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = consent.live.changed() => {},
                _ = stream.read_u8() => {},
                _ = observe => {},
            }
            Err(io::ErrorKind::ConnectionAborted.into())
        }
        request @ (Request::Open(_) | Request::OpenDatagram(_)) => {
            let (req, datagram) = match request {
                Request::Open(req) => (req, false),
                Request::OpenDatagram(req) => (req, true),
                _ => unreachable!(),
            };
            let scope = req.scope(host);
            let id = req.service_id;
            let approval = match host.approved_service(&scope, grant, req.consumer_id, &id, datagram) {
                Ok(approval) => approval,
                Err(error) => return time::timeout_at(deadline, reject(stream, error)).await?,
            };
            if datagram {
                return crate::server::service_datagram::open(host, stream, &id, &approval, deadline).await;
            }
            let mut consent = approval.consent.clone();
            let (mut bridge, pipe) = tokio::io::duplex(8192);
            let (ready, proven) = oneshot::channel();
            let relay = host.relay_service(&scope, &id, &approval, pipe, ready);
            tokio::pin!(relay);
            let result = time::timeout_at(deadline, async {
                tokio::select! {
                    biased;
                    _ = consent.changed() => Err(io::ErrorKind::PermissionDenied.into()),
                    result = &mut relay => result.and(Err(io::ErrorKind::ConnectionAborted.into())),
                    result = proven => result.map_err(io::Error::other),
                }
            }).await?;
            if let Err(error) = result {
                return time::timeout_at(deadline, reject(stream, error)).await?;
            }
            time::timeout_at(deadline, approval.fenced(reply(stream, &json!({"ok":true})))).await??;
            time::timeout(MAX_TUNNEL_TIME, async {
                tokio::select! {
                    biased;
                    _ = consent.changed() => Err(io::ErrorKind::PermissionDenied.into()),
                    result = async {
                        tokio::try_join!(relay, approval.fenced(async {
                            tokio::io::copy_bidirectional(stream, &mut bridge).await.map(|_| ())
                        }))?;
                        Ok(())
                    } => result,
                }
            }).await?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_cannot_override_destination() {
        let mut request = json!({"op":"open","parentSessionId":"ses_parent","runGeneration":1,"consumerId":Uuid::new_v4(),"serviceId":"svc_test"});
        assert!(matches!(serde_json::from_value::<Request>(request.clone()), Ok(Request::Open(_))));
        for key in ["port", "host", "protocol", "exposureId", "sessionToken"] {
            request[key] = json!(1234);
            assert!(serde_json::from_value::<Request>(request.clone()).is_err(), "{key}");
            request.as_object_mut().unwrap().remove(key);
        }
        request["op"] = json!("list");
        assert!(serde_json::from_value::<Request>(request.clone()).is_err());
        request.as_object_mut().unwrap().remove("serviceId");
        assert!(matches!(serde_json::from_value::<Request>(request), Ok(Request::List(_))));
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected_before_body() {
        let (mut client, mut host) = tokio::io::duplex(4);
        client.write_u32(MAX_FRAME as u32 + 1).await.unwrap();
        assert!(matches!(read_request(&mut host).await, Err(e) if e.kind() == io::ErrorKind::InvalidData));
    }
}
