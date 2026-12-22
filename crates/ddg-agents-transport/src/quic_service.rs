//! Operator-only service discovery and ephemeral TCP consent over leased QUIC.
use std::{
    collections::HashMap, io, pin::Pin, sync::{Arc, Mutex},
    task::{Context, Poll}, time::Duration,
};

use ddg_agents_mesh::Stream;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::{oneshot, watch},
    task::JoinHandle,
    time,
};
use uuid::Uuid;

use crate::{dial::dial_quic, mesh::OperatorDial};

const MAX_FRAME: usize = 65_536;
const DIAL_TIMEOUT: Duration = Duration::from_secs(25);
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Dial(#[from] crate::DialError),
    #[error("Service connection setup timed out")]
    Timeout,
    #[error("Service stream unavailable: {0}")]
    Io(#[from] io::Error),
    #[error("Invalid service frame")]
    Frame,
    #[error("Service unavailable or not approved for this consumer")]
    Denied,
    #[error("Service protocol is unsupported")]
    Unsupported,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Service {
    pub service_id: String,
    pub protocol: String,
    pub port: u16,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Request<'a> {
    parent_session_id: &'a str,
    run_generation: u64,
    consumer_id: Uuid,
    #[serde(flatten)]
    operation: Operation<'a>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "lowercase", rename_all_fields = "camelCase")]
enum Operation<'a> {
    List,
    Approve { service_id: &'a str },
    Revoke { service_id: &'a str },
    Open { service_id: &'a str },
    #[serde(rename = "openDatagram")]
    OpenDatagram { service_id: &'a str },
}

#[derive(Deserialize)]
struct Reply {
    ok: bool,
    error: Option<String>,
    services: Option<Vec<Service>>,
}

async fn exchange(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), request: Request<'_>) -> Result<Reply, Error> {
    let request = serde_json::to_vec(&request).map_err(|_| Error::Frame)?;
    if request.len() > MAX_FRAME {
        return Err(Error::Frame);
    }
    stream.write_u8(0xFD).await?;
    stream.write_u32(request.len() as u32).await?;
    stream.write_all(&request).await?;
    stream.flush().await?;
    let len = stream.read_u32().await? as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(Error::Frame);
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    let reply: Reply = serde_json::from_slice(&bytes).map_err(|_| Error::Frame)?;
    if reply.ok {
        Ok(reply)
    } else if reply.error.as_deref() == Some("unsupported") {
        Err(Error::Unsupported)
    } else {
        Err(Error::Denied)
    }
}

struct Consent(Option<Stream>);

impl Consent {
    fn take(mut self) -> Stream { self.0.take().expect("service stream") }
}

impl Drop for Consent {
    fn drop(&mut self) {
        if let Some(stream) = &self.0 { stream.close(); }
    }
}

#[derive(Default)]
struct Approvals(Mutex<HashMap<String, Approval>>);

pub(crate) type ApprovalLease = watch::Receiver<bool>;

struct LiveApproval {
    lost: watch::Sender<bool>,
    reader: JoinHandle<()>,
}

impl LiveApproval {
    fn watch(wait_for_loss: impl Future<Output = ()> + Send + 'static) -> Self {
        let (lost, _) = watch::channel(false);
        let signal = lost.clone();
        let reader = tokio::spawn(async move {
            wait_for_loss.await;
            signal.send_replace(true);
        });
        Self { lost, reader }
    }
}

impl Drop for LiveApproval {
    fn drop(&mut self) {
        self.lost.send_replace(true);
        self.reader.abort();
    }
}

// After exchange, this is the sole reader. An idle approval carries no payload:
// EOF, a read error, or even an unexpected byte invalidates it.
async fn observe_approval(stream: &mut (impl AsyncRead + Unpin)) {
    let _ = stream.read_u8().await;
}

pub(crate) async fn approval_lost(lease: &mut ApprovalLease) {
    let _ = lease.wait_for(|lost| *lost).await;
}

#[derive(Default)]
struct Approval {
    live: Option<LiveApproval>,
    pending: Option<(Uuid, oneshot::Sender<()>)>,
}

struct Pending<'a> {
    approvals: &'a Approvals,
    id: &'a str,
    revision: Uuid,
}

impl Pending<'_> {
    fn publish(&self, mut consent: Consent) -> Result<ApprovalLease, Error> {
        let mut approvals = self.approvals.0.lock().expect("service approvals lock");
        let state = approvals.get_mut(self.id).ok_or(Error::Denied)?;
        if !state.pending.as_ref().is_some_and(|(revision, _)| *revision == self.revision) {
            return Err(Error::Denied);
        }
        let live = LiveApproval::watch(async move {
            observe_approval(consent.0.as_mut().expect("service stream")).await;
        });
        let lease = live.lost.subscribe();
        state.live = Some(live);
        state.pending = None;
        Ok(lease)
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut approvals = self.approvals.0.lock().expect("service approvals lock");
        if let Some(state) = approvals.get_mut(self.id)
            && state.pending.as_ref().is_some_and(|(revision, _)| *revision == self.revision)
        {
            state.pending = None;
            if state.live.is_none() { approvals.remove(self.id); }
        }
    }
}

/// A single consumer of services under one parent run. Clones share consent;
/// dropping the last clone closes all of this consumer's approval streams.
#[derive(Clone)]
pub struct ServiceTarget {
    dial: OperatorDial,
    pin: String,
    parent_session_id: String,
    run_generation: u64,
    consumer_id: Uuid,
    approvals: Arc<Approvals>,
}

impl ServiceTarget {
    pub(crate) fn new(dial: OperatorDial, pin: String, parent_session_id: String, run_generation: u64, consumer_id: Uuid) -> Self {
        Self { dial, pin, parent_session_id, run_generation, consumer_id, approvals: Default::default() }
    }

    async fn request(&self, operation: Operation<'_>) -> Result<(Reply, Stream), Error> {
        let stream = time::timeout(DIAL_TIMEOUT, dial_quic(&self.dial, &self.pin)).await.map_err(|_| Error::Timeout)??;
        // Explicitly close on cancellation as well as a failed frame exchange.
        let mut guard = Consent(Some(stream));
        let result = time::timeout(SETUP_TIMEOUT, exchange(guard.0.as_mut().expect("service stream"), Request {
            parent_session_id: &self.parent_session_id,
            run_generation: self.run_generation,
            consumer_id: self.consumer_id,
            operation,
        })).await.map_err(|_| Error::Timeout).and_then(|result| result);
        Ok((result?, guard.take()))
    }

    pub async fn list(&self) -> Result<Vec<Service>, Error> {
        self.request(Operation::List).await?.0.services.ok_or(Error::Frame)
    }

    /// Call only after explicit consent in a trusted operator UI.
    pub async fn approve(&self, service_id: &str) -> Result<(), Error> {
        self.approve_lease(service_id).await.map(|_| ())
    }

    pub(crate) async fn approve_lease(&self, service_id: &str) -> Result<ApprovalLease, Error> {
        let revision = Uuid::new_v4();
        let (cancel, canceled) = oneshot::channel();
        {
            let mut approvals = self.approvals.0.lock().expect("service approvals lock");
            let state = approvals.entry(service_id.into()).or_default();
            if state.pending.is_some() || state.live.as_ref().is_some_and(|live| !*live.lost.borrow()) {
                return Err(Error::Denied);
            }
            state.pending = Some((revision, cancel));
        }
        let pending = Pending { approvals: &self.approvals, id: service_id, revision };
        let (_, stream) = tokio::select! {
            biased;
            _ = canceled => return Err(Error::Denied),
            result = self.request(Operation::Approve { service_id }) => result?,
        };
        pending.publish(Consent(Some(stream)))
    }

    pub async fn revoke(&self, service_id: &str) -> Result<(), Error> {
        self.approvals.0.lock().expect("service approvals lock").remove(service_id);
        self.request(Operation::Revoke { service_id }).await?;
        Ok(())
    }

    pub async fn open(&self, service_id: &str) -> Result<Stream, Error> {
        Ok(self.request(Operation::Open { service_id }).await?.1)
    }

    pub(crate) async fn open_browser_stream(&self, service_id: &str) -> Result<impl AsyncRead + AsyncWrite + Unpin + use<>, Error> {
        let stream = self.open(service_id).await?;
        // Bridge cancellation must close the whole upstream connection, not just drop its halves.
        Ok(BrowserStream(Consent(Some(stream))))
    }

    /// Open an approved cooperative adapter, not a raw UDP socket.
    pub async fn open_datagram(&self, service_id: &str) -> Result<ServiceDatagram, Error> {
        let (_, stream) = self.request(Operation::OpenDatagram { service_id }).await?;
        Ok(ServiceDatagram { stream: Some(Consent(Some(stream))) })
    }
}

struct BrowserStream(Consent);

impl BrowserStream {
    fn stream(&mut self) -> Pin<&mut Stream> {
        Pin::new(self.0.0.as_mut().expect("browser stream"))
    }
}

impl AsyncRead for BrowserStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        self.stream().poll_read(cx, buf)
    }
}

impl AsyncWrite for BrowserStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.stream().poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream().poll_shutdown(cx)
    }
}

pub const MAX_DATAGRAM: usize = 65_507;

/// One exclusive adapter link. Drop closes the stream. Canceling I/O also closes
/// the link so a partial frame can never be resumed as a different datagram.
pub struct ServiceDatagram {
    stream: Option<Consent>,
}

impl ServiceDatagram {
    pub async fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_DATAGRAM { return Err(io::ErrorKind::InvalidInput.into()); }
        let mut stream = self.stream.take().ok_or(io::ErrorKind::NotConnected)?;
        let io = stream.0.as_mut().expect("datagram stream");
        io.write_u16(payload.len() as u16).await?;
        io.write_all(payload).await?;
        self.stream = Some(stream);
        Ok(())
    }

    pub async fn recv(&mut self) -> io::Result<Vec<u8>> {
        let mut stream = self.stream.take().ok_or(io::ErrorKind::NotConnected)?;
        let io = stream.0.as_mut().expect("datagram stream");
        let len = io.read_u16().await? as usize;
        if len > MAX_DATAGRAM { return Err(io::ErrorKind::InvalidData.into()); }
        let mut payload = vec![0; len];
        io.read_exact(&mut payload).await?;
        self.stream = Some(stream);
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn open_frame_uses_only_scope_and_id_and_leaves_payload() {
        let (mut client, mut server) = tokio::io::duplex(512);
        let consumer_id = Uuid::new_v4();
        let server = async {
            assert_eq!(server.read_u8().await.unwrap(), 0xFD);
            let mut bytes = vec![0; server.read_u32().await.unwrap() as usize];
            server.read_exact(&mut bytes).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({
                "op":"open", "parentSessionId":"ses_parent", "runGeneration":7,
                "consumerId":consumer_id, "serviceId":"svc_test"
            }));
            server.write_u32(11).await.unwrap();
            server.write_all(b"{\"ok\":true}!").await.unwrap();
        };
        let client = async {
            assert!(exchange(&mut client, Request {
                parent_session_id: "ses_parent", run_generation: 7, consumer_id,
                operation: Operation::Open { service_id: "svc_test" },
            }).await.unwrap().ok);
            assert_eq!(client.read_u8().await.unwrap(), b'!');
        };
        tokio::join!(client, server);
    }

    #[tokio::test]
    async fn revoked_pending_approval_cannot_publish_or_remove_its_replacement() {
        let approvals = Approvals::default();
        let (send, recv) = oneshot::channel();
        let revision = Uuid::new_v4();
        approvals.0.lock().unwrap().entry("a".into()).or_default().pending = Some((revision, send));
        let pending = Pending { approvals: &approvals, id: "a", revision };
        approvals.0.lock().unwrap().remove("a");
        assert!(recv.await.is_err());
        let (send, _recv) = oneshot::channel();
        let replacement = Uuid::new_v4();
        approvals.0.lock().unwrap().entry("a".into()).or_default().pending = Some((replacement, send));
        assert!(matches!(pending.publish(Consent(None)), Err(Error::Denied)));
        drop(pending);
        assert_eq!(approvals.0.lock().unwrap()["a"].pending.as_ref().unwrap().0, replacement);
    }

    #[tokio::test]
    async fn approval_reader_signals_only_its_lease_and_aborts_on_drop() {
        time::timeout(Duration::from_secs(2), async {
            let (mut a, peer_a) = tokio::io::duplex(1);
            let (mut b, mut peer_b) = tokio::io::duplex(1);
            let (mut c, mut peer_c) = tokio::io::duplex(1);
            let a = LiveApproval::watch(async move { observe_approval(&mut a).await });
            let b = LiveApproval::watch(async move { observe_approval(&mut b).await });
            let c = LiveApproval::watch(async move { observe_approval(&mut c).await });
            drop(peer_a);
            approval_lost(&mut a.lost.subscribe()).await;
            assert!(!*b.lost.borrow());
            peer_b.write_u8(1).await.unwrap(); // An approval stream carries no post-reply data.
            approval_lost(&mut b.lost.subscribe()).await;
            assert!(!*c.lost.borrow());
            let mut lease_c = c.lost.subscribe();
            drop(c);
            approval_lost(&mut lease_c).await;
            assert_eq!(peer_c.read(&mut [0]).await.unwrap(), 0);
            assert!(*a.lost.subscribe().borrow()); // Loss before subscription is retained.
        }).await.unwrap();
    }

    #[test]
    fn service_list_serializes_camel_case() {
        let value = json!({"serviceId":"svc_test","protocol":"tcp","port":1234});
        assert_eq!(serde_json::to_value(serde_json::from_value::<Service>(value.clone()).unwrap()).unwrap(), value);
    }
}
