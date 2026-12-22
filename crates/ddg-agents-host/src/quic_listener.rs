use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use ddg_agents_cloud::enrollment::Host as CloudHost;
use ddg_agents_mesh::{Host, Lease, LeaseRequest, Stream};
use tokio::{
    io::AsyncReadExt,
    sync::{Semaphore, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time,
};
use uuid::Uuid;

use crate::{host_service::HostService, quic_service};

pub(crate) const SETUP_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_CLIENTS: usize = 64;
static RELEASE_SLOTS: Semaphore = Semaphore::const_new(MAX_CLIENTS);

// The mesh monitor owns the only sender through its lease hook. Losing the
// hook (including on panic) invalidates the operator independently of wire I/O.
#[derive(Clone)]
pub(crate) struct OperatorGrant {
    pub lease: Lease,
    pub renewal: watch::Receiver<()>,
    pub stop: watch::Receiver<bool>,
}

impl OperatorGrant {
    pub fn is_live(&self) -> bool {
        !self.lease.operator_session_id.is_empty()
            && self.renewal.has_changed().is_ok()
            && self.stop.has_changed().is_ok()
            && !*self.stop.borrow()
    }

    pub async fn lost(mut self) {
        tokio::select! {
            _ = self.renewal.changed() => {},
            _ = self.stop.wait_for(|stopped| *stopped) => {},
        }
    }
}

pub(crate) struct Listener {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Listener {
    pub(crate) async fn start(
        service: Weak<HostService>,
        cloud: CloudHost,
        machine: Uuid,
        org: Uuid,
        relay: Option<&str>,
    ) -> Result<Self, ddg_agents_mesh::Error> {
        let host = Host::bind(relay).await?;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(run(host, cloud, machine, org, service, rx));
        Ok(Self { stop, task })
    }

    pub(crate) async fn stop(&mut self) {
        self.stop.send_replace(true);
        let _ = (&mut self.task).await;
    }
}

async fn publish(host: &Host, cloud: &CloudHost, machine: Uuid) {
    let endpoint = host.endpoint_id();
    let mut tick = time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if let Some(relay) = host.relay_url() {
            let _ = time::timeout(Duration::from_secs(3), async {
                let reply = cloud
                    .mesh_credential(machine)
                    .await?
                    .publish_endpoint(&endpoint, &relay)
                    .await?;
                if reply.machine_id != machine {
                    return Err(ddg_agents_cloud::Error::EnrollmentMismatch);
                }
                Ok(())
            })
            .await;
        }
    }
}

async fn lease(
    cloud: CloudHost,
    machine: Uuid,
    org: Uuid,
    request: LeaseRequest,
) -> ddg_agents_cloud::Result<Lease> {
    let reply = cloud
        .mesh_credential(machine)
        .await?
        .quic_lease(
            request.grant_id,
            &request.operator_endpoint_id,
            &request.host_endpoint_id,
        )
        .await?;
    if reply.machine_id != machine || reply.organization_id != org {
        return Err(ddg_agents_cloud::Error::EnrollmentMismatch);
    }
    Ok(Lease {
        machine_id: reply.machine_id.to_string(),
        organization_id: reply.organization_id.to_string(),
        operator_session_id: reply.operator_session_id.to_string(),
    })
}

fn release(cloud: CloudHost, machine: Uuid, request: LeaseRequest) {
    // Don't hold up listener shutdown; cap outstanding releases even across restarts.
    let Ok(slot) = RELEASE_SLOTS.try_acquire() else { return };
    tokio::spawn(async move {
        let _slot = slot;
        // Expiry is the fallback for any failure, including timeout.
        let _ = time::timeout(Duration::from_secs(2), async {
            cloud
                .mesh_credential(machine)
                .await?
                .release_quic_lease(
                    request.grant_id,
                    &request.operator_endpoint_id,
                    &request.host_endpoint_id,
                )
                .await
        })
        .await;
    });
}

pub(crate) async fn serve(
    service: Arc<HostService>,
    mut stream: Stream,
    grant: OperatorGrant,
) {
    let deadline = time::Instant::now() + SETUP_TIMEOUT;
    let first = tokio::select! {
        biased;
        _ = grant.clone().lost() => {
            stream.close();
            return;
        }
        first = time::timeout_at(deadline, stream.read_u8()) => first,
    };
    if !grant.is_live() {
        stream.close();
        return;
    }
    match first {
        Ok(Ok(quic_service::PREFIX)) => quic_service::serve(&service, stream, grant, deadline).await,
        Ok(Ok(0xFE)) => stream.close(), // Retired preview framing must not reach host RPC.
        Ok(Ok(byte)) => {
            stream.replay_first_byte(byte);
            let _ = crate::server::handle_quic(service, stream, grant).await;
        }
        _ => stream.close(),
    }
}

async fn run(
    host: Host,
    cloud: CloudHost,
    machine: Uuid,
    org: Uuid,
    service: Weak<HostService>,
    mut stop: watch::Receiver<bool>,
) {
    let mut clients = JoinSet::new();
    {
        let publish = publish(&host, &cloud, machine);
        tokio::pin!(publish);
        loop {
            tokio::select! {
                biased;
                _ = async { let _ = stop.wait_for(|stop| *stop).await; } => break,
                _ = clients.join_next(), if !clients.is_empty() => {},
                _ = &mut publish => break,
                pending = host.accept() => {
                    let Some(pending) = pending else { break };
                    // Bound outstanding remote handshakes and sessions, independently of local IPC.
                    if clients.len() >= MAX_CLIENTS { continue; }
                    let cloud = cloud.clone();
                    let Some(service) = service.upgrade() else { break };
                    let mut stop = stop.clone();
                    clients.spawn(async move {
                        let (renewal, live) = watch::channel(());
                        let (capture, mut request) = oneshot::channel();
                        let mut capture = Some(capture);
                        let lease_cloud = cloud.clone();
                        let result = tokio::select! {
                            biased;
                            _ = stop.wait_for(|stop| *stop) => return,
                            result = pending.authorize(move |req: LeaseRequest| {
                                let _keep_alive = &renewal;
                                if let Some(capture) = capture.take() {
                                    let _ = capture.send(req.clone());
                                }
                                lease(lease_cloud.clone(), machine, org, req)
                            }) => result,
                        };
                        if let Ok((stream, lease)) = result {
                            let grant = OperatorGrant { lease, renewal: live, stop };
                            serve(service, stream, grant).await;
                            if let Ok(request) = request.try_recv() {
                                release(cloud, machine, request);
                            }
                        }
                    });
                }
            }
        }
    }
    host.close().await;
    // Let every framed client invalidate its attachment state and close its Core connection.
    while clients.join_next().await.is_some() {}
}
