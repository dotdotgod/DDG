//! Cloud-authorized DDG byte streams over authenticated iroh QUIC.

use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMode, RelayUrl, SecretKey,
    TransportAddr, Watcher,
    endpoint::{
        Connection, ConnectionError, Incoming, QuicTransportConfig, RecvStream, SendStream, presets,
    },
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    task::JoinHandle,
    time::{self, Instant},
};
use uuid::Uuid;

const ALPN: &[u8] = b"ddg-mesh/1";
const ACCEPTED: u8 = 1;
const GRANT_BYTES: usize = 16;
const MAX_INITIAL_BYTES: usize = 256;
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
// Cover a short reconnect window, not long-term changes to NAT or network.
const HINT_TTL: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const GRANT_TIMEOUT: Duration = Duration::from_secs(5);
const LEASE_PERIOD: Duration = Duration::from_secs(3);
const LEASE_TIMEOUT: Duration = Duration::from_secs(3);
const DENIED: u32 = 1;
const REVOKED: u32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid mesh endpoint ID")]
    InvalidEndpointId,
    #[error("invalid mesh relay URL")]
    InvalidRelayUrl,
    #[error("invalid mesh grant ID")]
    InvalidGrantId,
    #[error("could not bind mesh endpoint")]
    Bind,
    #[error("mesh connection failed")]
    Connection,
    #[error("mesh connection timed out")]
    Timeout,
    #[error("DDG_QUIC_PROBE must be direct or relay")]
    InvalidProbe,
    #[error("mesh QUIC probe: {0} path not selected before timeout")]
    ProbeTimeout(&'static str),
    #[error("mesh grant handshake failed")]
    Handshake,
    #[error("mesh lease denied")]
    Denied,
    #[error("mesh lease revoked")]
    Revoked,
    #[error("mesh connection closed")]
    Closed,
}

fn endpoint_id(value: &str) -> Result<EndpointId, Error> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).map_err(|_| Error::InvalidEndpointId)?;
    if value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(Error::InvalidEndpointId);
    }
    EndpointId::from_bytes(&bytes).map_err(|_| Error::InvalidEndpointId)
}

fn relay_url(value: &str) -> Result<RelayUrl, Error> {
    // Validate before constructing a RelayUrl; iroh can log the URL when normalizing its path.
    let url = url::Url::parse(value).map_err(|_| Error::InvalidRelayUrl)?;
    if url.scheme() != "https"
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::InvalidRelayUrl);
    }
    Ok(url.into())
}

fn custom_relay(url: RelayUrl) -> RelayMode {
    RelayMode::Custom(RelayConfig::new(url, None).into())
}

fn endpoint(key: SecretKey, host: bool, mode: RelayMode) -> iroh::endpoint::Builder {
    Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .relay_mode(mode)
        .clear_address_lookup()
        .alpns(if host { vec![ALPN.to_vec()] } else { vec![] })
        .transport_config(transport_config(host).build())
}

fn transport_config(host: bool) -> iroh::endpoint::QuicTransportConfigBuilder {
    QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(u32::from(host).into())
        .max_concurrent_uni_streams(0u32.into())
        .datagram_receive_buffer_size(None)
}

fn registered_transport_config() -> QuicTransportConfig {
    // Match iroh's direct path idle timeout: three 5-second heartbeats.
    transport_config(false)
        .max_idle_timeout(Some(iroh::endpoint::VarInt::from_u32(15_000).into()))
        .build()
}

#[derive(Clone, Copy)]
enum Probe {
    Direct,
    Relay,
}

impl Probe {
    fn configured() -> Result<Option<Self>, Error> {
        match std::env::var("DDG_QUIC_PROBE").as_deref() {
            Err(std::env::VarError::NotPresent) => Ok(None),
            Ok("direct") => Ok(Some(Self::Direct)),
            Ok("relay") => Ok(Some(Self::Relay)),
            _ => Err(Error::InvalidProbe),
        }
    }

    fn builder(probe: Option<Self>, key: SecretKey, mode: RelayMode) -> iroh::endpoint::Builder {
        let builder = endpoint(key, false, mode);
        if matches!(probe, Some(Self::Relay)) {
            builder.clear_ip_transports()
        } else {
            builder
        }
    }

    async fn confirm(self, conn: &Connection) -> Result<(), Error> {
        let name = match self {
            Self::Direct => "direct",
            Self::Relay => "relay",
        };
        let selected = time::timeout(PROBE_TIMEOUT, async {
            conn.paths_stream()
                .wait_any(|path| {
                    path.is_selected()
                        && match self {
                            Self::Direct => path.is_ip(),
                            Self::Relay => path.is_relay(),
                        }
                })
                .await
                .is_some()
        })
        .await;
        match selected {
            Ok(true) => {
                eprintln!("path={name}");
                Ok(())
            }
            Ok(false) => Err(conn.close_reason().map_or(Error::Closed, connection_error)),
            Err(_) => {
                conn.close(0u32.into(), b"");
                Err(Error::ProbeTimeout(name))
            }
        }
    }
}

/// One in-memory path candidate shared only within a dial and its clones.
#[derive(Clone, Default)]
pub struct ReconnectHint(Arc<Mutex<Option<DirectPath>>>);

struct DirectPath {
    host: EndpointId,
    relay: String,
    addr: SocketAddr,
    expires_at: Instant,
}

impl ReconnectHint {
    fn take_candidate(&self, host: EndpointId, relay: &str) -> Option<SocketAddr> {
        let mut slot = self.0.lock().ok()?;
        let path = slot.as_ref()?;
        if path.expires_at <= Instant::now() {
            *slot = None;
        } else if path.host == host && path.relay == relay {
            // If a stale address disrupts the handshake, the next retry is relay-only.
            return slot.take().map(|path| path.addr);
        }
        None
    }
}

fn dial_address(
    host: EndpointId,
    relay: &str,
    url: RelayUrl,
    hint: Option<&ReconnectHint>,
) -> EndpointAddr {
    // iroh sends initial packets on both candidates; no direct-only attempt or delay.
    let target = EndpointAddr::new(host).with_relay_url(url);
    match hint.and_then(|hint| hint.take_candidate(host, relay)) {
        Some(addr) => target.with_ip_addr(addr),
        None => target,
    }
}

/// A fresh in-memory key, either for a cold dial or registered for outbound relay use.
pub struct Operator(SecretKey);

impl Default for Operator {
    fn default() -> Self {
        Self(SecretKey::generate())
    }
}

impl Operator {
    /// Lowercase hex ID to submit as `operatorEndpointId` when requesting the grant.
    pub fn endpoint_id(&self) -> String {
        hex::encode(self.0.public().as_bytes())
    }

    /// Consume the key and dial the endpoint returned by the Cloud connect response.
    /// `DDG_QUIC_PROBE=direct|relay` requires that path to be selected before returning.
    pub async fn connect(
        self,
        host_endpoint_id: &str,
        relay: &str,
        grant_id: &str,
    ) -> Result<Stream, Error> {
        let grant = Uuid::parse_str(grant_id).map_err(|_| Error::InvalidGrantId)?;
        self.connect_with_hint(host_endpoint_id, relay, grant, None, &[])
            .await
    }

    /// As in connect(), but an authenticated direct path may seed the next dial.
    /// Only a generated, non-secret terminal hello and optional fixed catalog subscription
    /// may follow the grant before ACCEPTED. Pass an empty slice for other streams.
    pub async fn connect_with_hint(
        self,
        host_endpoint_id: &str,
        relay: &str,
        grant: Uuid,
        hint: Option<&ReconnectHint>,
        initial: &[u8],
    ) -> Result<Stream, Error> {
        let id = endpoint_id(host_endpoint_id)?;
        let url = relay_url(relay)?;
        let mode = if RelayMode::Default.relay_map().contains(&url) {
            RelayMode::Default
        } else {
            custom_relay(url.clone())
        };
        let probe = Probe::configured()?;
        let ep = Probe::builder(probe, self.0, mode)
            .bind().await.map_err(|_| Error::Bind)?;
        connect_granted(ep, id, relay, url, grant, probe, hint, initial).await
    }

    /// Only bind after Cloud registered this key. No ALPN listeners or address lookup.
    pub async fn bind_registered(self, relay: String) -> Result<WarmEndpoint, Error> {
        let url = relay_url(&relay)?;
        let probe = Probe::configured()?;
        let ep = Probe::builder(probe, self.0, custom_relay(url.clone()))
            .transport_config(registered_transport_config())
            .bind().await.map_err(|_| Error::Bind)?;
        Ok(WarmEndpoint { ep, relay, url, probe })
    }
}

#[derive(Clone)]
pub struct WarmEndpoint {
    ep: Endpoint,
    relay: String,
    url: RelayUrl,
    probe: Option<Probe>,
}

impl WarmEndpoint {
    pub fn endpoint_id(&self) -> String {
        hex::encode(self.ep.id().as_bytes())
    }

    pub fn relay_matches(&self, relay: &str) -> Result<bool, Error> {
        // Keep invalid URLs fail-closed, rather than requesting another grant.
        Ok(self.relay == relay || self.url == relay_url(relay)?)
    }

    pub fn relay_ready(&self) -> bool {
        !self.ep.is_closed() && self.ep.home_relay_status().get().iter()
            .any(|status| status.url() == &self.url && status.is_connected())
    }

    /// As in Operator::connect_with_hint(), using this registered endpoint.
    pub async fn connect(
        self, host_endpoint_id: &str, relay: &str, grant_id: Uuid, hint: Option<&ReconnectHint>,
        initial: &[u8],
    ) -> Result<Stream, Error> {
        connect_granted(self.ep, endpoint_id(host_endpoint_id)?, relay, self.url, grant_id, self.probe, hint, initial).await
    }
}

async fn connect_granted(
    ep: Endpoint, host: EndpointId, relay: &str, url: RelayUrl, grant: Uuid,
    probe: Option<Probe>, hint: Option<&ReconnectHint>, initial: &[u8],
) -> Result<Stream, Error> {
    let hint = if matches!(probe, Some(Probe::Relay)) { None } else { hint };
    let address = dial_address(host, relay, url, hint);
    dial(ep, address, grant, probe, hint.map(|hint| (hint.clone(), relay.into())), initial).await
}

/// The host key stays in memory for the lifetime of this listener.
pub struct Host(Endpoint, Option<RelayUrl>);

impl Host {
    /// `None` uses the default iroh relays; a custom relay must use HTTPS.
    pub async fn bind(relay: Option<&str>) -> Result<Self, Error> {
        let relay = relay.map(relay_url).transpose()?;
        let mode = relay.clone().map_or(RelayMode::Default, custom_relay);
        let ep = endpoint(SecretKey::generate(), true, mode)
            .bind()
            .await
            .map_err(|_| Error::Bind)?;
        Ok(Self(ep, relay))
    }

    pub fn endpoint_id(&self) -> String {
        hex::encode(self.0.id().as_bytes())
    }

    /// A private relay may need the published endpoint ID to admit this host.
    /// With default relays, still wait for a connected relay before publishing.
    pub fn relay_url(&self) -> Option<String> {
        if let Some(relay) = &self.1 {
            return Some(relay.to_string());
        }
        self.0
            .home_relay_status()
            .get()
            .iter()
            .find(|relay| relay.is_connected())
            .map(|relay| relay.url().to_string())
    }

    /// Wait for the next candidate. Authorize candidates in separate, bounded caller tasks
    /// so a slow handshake cannot block the accept loop. None means the listener closed.
    pub async fn accept(&self) -> Option<Pending> {
        self.0.accept().await.map(|incoming| Pending {
            incoming,
            host_id: self.0.id(),
        })
    }

    /// Close the listener and all active streams.
    pub async fn close(&self) {
        self.0.close().await;
    }
}

pub struct Pending {
    incoming: Incoming,
    host_id: EndpointId,
}

/// Arguments to the Cloud host lease endpoint. Endpoint IDs come from authenticated QUIC,
/// never from peer-supplied handshake fields.
#[derive(Clone)]
pub struct LeaseRequest {
    pub grant_id: Uuid,
    pub operator_endpoint_id: String,
    pub host_endpoint_id: String,
}

/// The authorized context returned by Cloud. It must remain unchanged on renewal.
#[derive(Clone, PartialEq, Eq)]
pub struct Lease {
    pub operator_session_id: String,
    pub organization_id: String,
    pub machine_id: String,
}

impl Pending {
    /// Return the raw stream and verified lease only after a positive lease check.
    /// The hook must perform a fresh check each time and return Err on any failure.
    /// It is canceled if the peer disconnects or the check times out. After
    /// revocation, host I/O returns `PermissionDenied` even for buffered bytes.
    pub async fn authorize<F, Fut, E>(self, mut check: F) -> Result<(Stream, Lease), Error>
    where
        F: FnMut(LeaseRequest) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Lease, E>> + Send + 'static,
        E: 'static,
    {
        let conn = time::timeout(GRANT_TIMEOUT, self.incoming)
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Connection)?;
        let (mut stream, grant_id) = time::timeout(GRANT_TIMEOUT, async {
            let (tx, mut rx) = conn.accept_bi().await.map_err(connection_error)?;
            // The initial stream is still open, so no replacement credit has been issued.
            conn.set_max_concurrent_bi_streams(0u32.into());
            let mut bytes = [0; GRANT_BYTES];
            rx.read_exact(&mut bytes)
                .await
                .map_err(|_| Error::Handshake)?;
            Ok::<_, Error>((Stream::new(conn.clone(), tx, rx), Uuid::from_bytes(bytes)))
        })
        .await
        .map_err(|_| Error::Timeout)??;
        let request = LeaseRequest {
            grant_id,
            operator_endpoint_id: hex::encode(conn.remote_id().as_bytes()),
            host_endpoint_id: hex::encode(self.host_id.as_bytes()),
        };
        let lease = match check_lease(&conn, &mut check, &request).await? {
            Some(lease) => lease,
            None => {
                conn.close(DENIED.into(), b"denied");
                return Err(Error::Denied);
            }
        };
        let first_renewal = Instant::now() + LEASE_PERIOD;
        time::timeout(GRANT_TIMEOUT, stream.tx.write_all(&[ACCEPTED]))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Handshake)?;
        let active = Arc::new(Mutex::new(true));
        stream.lease_active = Some(active.clone());
        stream.monitor = Some(tokio::spawn(renew(
            LeaseMonitor { conn, active },
            request,
            check,
            lease.clone(),
            first_renewal,
        )));
        Ok((stream, lease))
    }
}

async fn check_lease<F, Fut, E>(
    conn: &Connection,
    check: &mut F,
    request: &LeaseRequest,
) -> Result<Option<Lease>, Error>
where
    F: FnMut(LeaseRequest) -> Fut,
    Fut: Future<Output = Result<Lease, E>>,
{
    tokio::select! {
        biased;
        reason = conn.closed() => Err(connection_error(reason)),
        result = time::timeout(LEASE_TIMEOUT, async { check(request.clone()).await }) =>
            Ok(result.ok().and_then(Result::ok)),
    }
}

// Also runs if the task is canceled before its first poll or unwinds from a panic.
struct LeaseMonitor {
    conn: Connection,
    active: Arc<Mutex<bool>>,
}

impl Drop for LeaseMonitor {
    fn drop(&mut self) {
        *self.active.lock().unwrap_or_else(|err| err.into_inner()) = false;
        self.conn.close(REVOKED.into(), b"revoked");
    }
}

async fn renew<F, Fut, E>(
    monitor: LeaseMonitor,
    request: LeaseRequest,
    mut check: F,
    lease: Lease,
    start: Instant,
) where
    F: FnMut(LeaseRequest) -> Fut,
    Fut: Future<Output = Result<Lease, E>>,
{
    let mut interval = time::interval_at(start, LEASE_PERIOD);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = monitor.conn.closed() => return,
            _ = interval.tick() => {},
        }
        if !matches!(check_lease(&monitor.conn, &mut check, &request).await,
            Ok(Some(current)) if current == lease)
        {
            return;
        }
    }
}

async fn dial(
    ep: Endpoint,
    address: EndpointAddr,
    grant: Uuid,
    probe: Option<Probe>,
    reconnect_hint: Option<(ReconnectHint, String)>,
    initial: &[u8],
) -> Result<Stream, Error> {
    // Keep the whole pre-ack write within a small, fixed bound.
    let mut wire = [0; GRANT_BYTES + MAX_INITIAL_BYTES];
    let (grant_bytes, initial_space) = wire.split_at_mut(GRANT_BYTES);
    grant_bytes.copy_from_slice(grant.as_bytes());
    initial_space.get_mut(..initial.len()).ok_or(Error::Handshake)?.copy_from_slice(initial);
    let mut stream = time::timeout(DIAL_TIMEOUT, async {
        let conn = ep
            .connect(address, ALPN)
            .await
            .map_err(|_| Error::Connection)?;
        let (tx, rx) = conn.open_bi().await.map_err(connection_error)?;
        Ok::<_, Error>(Stream::new(conn, tx, rx))
    })
    .await
    .map_err(|_| Error::Timeout)??;
    time::timeout(GRANT_TIMEOUT + LEASE_TIMEOUT, async {
        stream
            .tx
            .write_all(&wire[..GRANT_BYTES + initial.len()])
            .await
            .map_err(|_| stream.handshake_error())?;
        let mut ack = [0];
        stream
            .rx
            .read_exact(&mut ack)
            .await
            .map_err(|_| stream.handshake_error())?;
        if ack != [ACCEPTED] {
            return Err(Error::Handshake);
        }
        Ok(())
    })
    .await
    .map_err(|_| Error::Timeout)??;
    if let Some(probe) = probe {
        probe.confirm(&stream.conn).await?;
    }
    stream.operator_endpoint = Some(ep);
    stream.reconnect_hint = reconnect_hint;
    Ok(stream)
}

fn connection_error(error: ConnectionError) -> Error {
    match error {
        ConnectionError::ApplicationClosed(close) if close.error_code == DENIED.into() => {
            Error::Denied
        }
        ConnectionError::ApplicationClosed(close) if close.error_code == REVOKED.into() => {
            Error::Revoked
        }
        _ => Error::Closed,
    }
}

/// A single raw byte stream. Use Tokio's AsyncRead/AsyncWrite (including split if needed).
/// Write shutdown gracefully finishes that direction; close() terminates both directions.
pub struct Stream {
    conn: Connection,
    tx: SendStream,
    rx: RecvStream,
    lease_active: Option<Arc<Mutex<bool>>>,
    monitor: Option<JoinHandle<()>>,
    operator_endpoint: Option<Endpoint>,
    reconnect_hint: Option<(ReconnectHint, String)>,
    replay: Option<u8>,
}

impl Stream {
    fn new(conn: Connection, tx: SendStream, rx: RecvStream) -> Self {
        Self {
            conn,
            tx,
            rx,
            lease_active: None,
            monitor: None,
            operator_endpoint: None,
            reconnect_hint: None,
            replay: None,
        }
    }

    pub fn close(&self) {
        self.conn.close(0u32.into(), b"");
    }

    /// Put back the discriminator read by the host before entering the terminal protocol.
    pub fn replay_first_byte(&mut self, byte: u8) {
        assert!(self.replay.replace(byte).is_none());
    }

    /// After write shutdown, wait until QUIC acknowledges the final bytes before dropping the stream.
    pub async fn wait_send_ack(&self) -> io::Result<()> {
        match self.tx.stopped().await {
            Ok(None) => Ok(()),
            _ => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    /// Observe remote close or lease revocation, even while the stream is idle.
    pub async fn closed(&self) -> Error {
        connection_error(self.conn.closed().await)
    }

    fn handshake_error(&self) -> Error {
        self.conn
            .close_reason()
            .map_or(Error::Handshake, connection_error)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Sample after any late upgrade to direct, without waiting or spawning a task.
        if let Some((hint, relay)) = self.reconnect_hint.take()
            && let Some(addr) = self.conn.paths().iter().find_map(|path| {
                match path.remote_addr() {
                    TransportAddr::Ip(addr) if path.is_selected() => Some(*addr),
                    _ => None,
                }
            })
            && let Ok(mut slot) = hint.0.lock()
        {
            *slot = Some(DirectPath {
                host: self.conn.remote_id(),
                relay,
                addr,
                expires_at: Instant::now() + HINT_TTL,
            });
        }
        if let Some(task) = &self.monitor {
            task.abort();
        }
    }
}

fn poll_with_lease<T>(
    active: &Option<Arc<Mutex<bool>>>,
    poll: impl FnOnce() -> Poll<io::Result<T>>,
) -> Poll<io::Result<T>> {
    let Some(active) = active else { return poll() };
    // QUIC can return already-buffered bytes after close; serialize each I/O poll with revocation.
    match active.lock() {
        Ok(active) if *active => poll(),
        _ => Poll::Ready(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            Error::Revoked,
        ))),
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        poll_with_lease(&this.lease_active, || {
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            if let Some(byte) = this.replay.take() {
                buf.put_slice(&[byte]);
                return Poll::Ready(Ok(()));
            }
            Pin::new(&mut this.rx).poll_read(cx, buf)
        })
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        poll_with_lease(&this.lease_active, || {
            AsyncWrite::poll_write(Pin::new(&mut this.tx), cx, buf)
        })
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        poll_with_lease(&this.lease_active, || Pin::new(&mut this.tx).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        poll_with_lease(&this.lease_active, || {
            Pin::new(&mut this.tx).poll_shutdown(cx)
        })
    }
}

#[cfg(feature = "test-support")]
pub mod test_support;

#[cfg(test)]
mod tests;
