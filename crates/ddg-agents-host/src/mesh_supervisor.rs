use ddg_agents_cloud::{
    client::Client,
    enrollment::{Host, LocalEnrollment},
    mesh::{ConfirmedNode, Protocol, Route, RouteSnapshot},
    origin::Origin,
    store::Store,
};
use ddg_agents_proto::rpc::RpcError;
use ddg_agents_transport::mesh;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, Command},
    sync::{Mutex, OwnedMutexGuard},
    task::JoinHandle,
};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    origin: String,
    machine_id: Uuid,
    organization_id: Uuid,
    mesh_node_id: Uuid,
    control_url: String,
    confirmed: Option<ConfirmedNode>,
}

struct Running {
    child: Child,
    boot: String,
    lease: JoinHandle<Result<(), mesh::Error>>,
    published_revision: u64,
    lease_status: tokio::sync::watch::Receiver<Value>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.lease.abort();
    }
}

pub struct MeshSupervisor {
    run: PathBuf,
    state: PathBuf,
    host_id: String,
    running: Arc<Mutex<Option<Running>>>,
    handed_off: AtomicBool,
}

pub struct Pause {
    held: Option<OwnedMutexGuard<Option<Running>>>,
    supervisor: Arc<MeshSupervisor>,
    resume_on_drop: bool,
}
impl Pause {
    pub fn handed_off(&mut self) {
        self.resume_on_drop = false;
        self.supervisor.handed_off.store(true, Ordering::Release);
    }
}
impl Drop for Pause {
    fn drop(&mut self) {
        drop(self.held.take());
        if self.resume_on_drop {
            let supervisor = self.supervisor.clone();
            tokio::spawn(async move {
                let _ = supervisor.resume().await;
            });
        }
    }
}

fn bootstrap_line(auth_key: &str, state_key: &str) -> Result<Zeroizing<Vec<u8>>, RpcError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Bootstrap<'a> {
        auth_key: &'a str,
        state_key: &'a str,
    }
    let mut wire = Zeroizing::new(Vec::new());
    serde_json::to_writer(&mut *wire, &Bootstrap { auth_key, state_key }).map_err(unavailable)?;
    wire.push(b'\n');
    Ok(wire)
}

fn unavailable(_: impl std::fmt::Display) -> RpcError {
    RpcError::host_offline("host mesh operation failed")
}
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, RpcError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(unavailable),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(unavailable(err)),
    }
}
fn save(path: &Path, value: &impl Serialize) -> Result<(), RpcError> {
    ddg_agents_os::fs::write_atomic(path, &serde_json::to_vec(value).map_err(unavailable)?)
        .map_err(unavailable)
}

async fn publish_routes(
    host: &Host,
    machine: Uuid,
    routes: &RouteSnapshot,
    applied: &mut u64,
) -> Result<(), RpcError> {
    if routes.snapshot_revision > *applied {
        let reply = host
            .mesh_credential(machine)
            .await
            .map_err(unavailable)?
            .routes(routes)
            .await
            .map_err(unavailable)?;
        if reply.snapshot_revision != routes.snapshot_revision {
            return Err(unavailable("unexpected route revision"));
        }
        *applied = reply.snapshot_revision;
    }
    Ok(())
}

impl MeshSupervisor {
    pub fn start(run: PathBuf, state: PathBuf, host_id: String) -> Arc<Self> {
        let this = Arc::new(Self {
            run,
            state,
            host_id,
            running: Arc::new(Mutex::new(None)),
            handed_off: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&this);
        tokio::spawn(async move {
            while let Some(supervisor) = weak.upgrade() {
                let _ = supervisor.resume().await;
                drop(supervisor);
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
        this
    }

    pub async fn pause(self: &Arc<Self>) -> Result<Pause, RpcError> {
        let held = self.running.clone().lock_owned().await;
        let mut pause = Pause {
            held: Some(held),
            supervisor: self.clone(),
            resume_on_drop: true,
        };
        self.stop(pause.held.as_mut().unwrap()).await?;
        Ok(pause)
    }

    fn socket(&self) -> PathBuf {
        self.run.join("mesh-host.sock")
    }
    fn node_path(&self) -> PathBuf {
        self.state.join("mesh-node.json")
    }
    fn enabled_path(&self) -> PathBuf {
        self.state.join("mesh-enabled.json")
    }
    fn route_path(&self) -> PathBuf {
        self.state.join("routes.json")
    }

    async fn stop(&self, running: &mut Option<Running>) -> Result<(), RpcError> {
        if let Some(child) = running.as_mut() {
            // Close registered mesh streams before killing the userspace TCP stack.
            if !child.boot.is_empty() {
                let _ = self.gate(&child.boot, false).await;
            }
            child.lease.abort();
            #[cfg(unix)]
            if let Some(pid) = child.child.id() {
                // Let tsnet close its map poll and peer sockets before making a successor.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
                if tokio::time::timeout(Duration::from_millis(500), child.child.wait())
                    .await
                    .is_err()
                {
                    child.child.start_kill().map_err(unavailable)?;
                }
            }
            #[cfg(not(unix))]
            child.child.start_kill().map_err(unavailable)?;
            child.child.wait().await.map_err(unavailable)?;
            let child = running.take().expect("stopped child");
            if !child.lease.is_finished() {
                // Never poll a completed JoinHandle twice if pause was cancelled.
                let mut child = child;
                let _ = (&mut child.lease).await;
            }
            #[cfg(unix)]
            match std::fs::remove_file(self.socket()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(unavailable(e)),
            }
        }
        Ok(())
    }

    async fn host(&self, origin: &str) -> Result<Host, RpcError> {
        let origin = Origin::parse(origin).map_err(unavailable)?;
        let store = Store::platform(self.state.clone())
            .await
            .map_err(unavailable)?;
        Host::new(
            Client::new(origin).map_err(unavailable)?,
            store,
            &self.host_id,
        )
        .map_err(unavailable)
    }

    async fn resume(&self) -> Result<(), RpcError> {
        let mut running = self.running.lock().await;
        if self.handed_off.load(Ordering::Acquire) || read(&self.enabled_path())? != Some(true) {
            return Ok(());
        }
        if let Some(current) = running.as_mut() {
            if current.child.try_wait().map_err(unavailable)?.is_none()
                && !current.lease.is_finished()
            {
                let routes = self.routes()?;
                if routes.snapshot_revision > current.published_revision {
                    let node = read::<Node>(&self.node_path())?
                        .ok_or_else(|| unavailable("missing mesh enrollment"))?;
                    let host = self.host(&node.origin).await?;
                    publish_routes(
                        &host,
                        node.machine_id,
                        &routes,
                        &mut current.published_revision,
                    )
                    .await?;
                }
                return Ok(());
            }
            self.stop(&mut running).await?;
        }
        if let Some(node) = read::<Node>(&self.node_path())? {
            let host = self.host(&node.origin).await?;
            self.enroll(
                &mut running,
                &host,
                node.origin.clone(),
                node.machine_id,
                node.organization_id,
            )
            .await?;
        }
        Ok(())
    }

    async fn enroll(
        &self,
        running: &mut Option<Running>,
        host: &Host,
        origin: String,
        machine: Uuid,
        org: Uuid,
    ) -> Result<(), RpcError> {
        use ddg_agents_cloud::{ApiCode, Error};
        let credential = host.mesh_credential(machine).await.map_err(unavailable)?;
        let mut replacing = false;
        if let Some(node) = read::<Node>(&self.node_path())?
            .filter(|n| n.machine_id == machine && n.origin == origin)
        {
            let lease = credential.lease().await.map_err(unavailable)?;
            if lease.active && lease.mesh_node_id == Some(node.mesh_node_id) {
                return self.launch(running, host, node, None).await;
            }
            // Recover a registered but not yet confirmed node before abandoning it.
            if node.confirmed.is_none()
                && self
                    .state
                    .join("mesh-host")
                    .join(node.mesh_node_id.to_string())
                    .join("tailscaled.state.enc")
                    .is_file()
            {
                return self.launch(running, host, node, None).await;
            }
            replacing = true;
            match credential.leave(node.mesh_node_id).await {
                Ok(())
                | Err(Error::Api {
                    status: 404,
                    code: ApiCode::MeshNodeNotFound,
                }) => {}
                Err(e) => return Err(unavailable(e)),
            }
        }
        let join = credential.join().await.map_err(unavailable)?;
        if replacing {
            // Cloud permanently tombstones exposures on leave; don't recycle their IDs.
            let mut routes = self.routes()?;
            if !routes.routes.is_empty() {
                for route in &mut routes.routes {
                    route.exposure_id = Uuid::new_v4();
                }
                routes.snapshot_revision = routes
                    .snapshot_revision
                    .checked_add(1)
                    .ok_or_else(|| unavailable("revision exhausted"))?;
                save(&self.route_path(), &routes)?;
            }
        }
        let node = Node {
            origin,
            machine_id: machine,
            organization_id: org,
            mesh_node_id: join.mesh_node_id,
            control_url: join.control_url.clone(),
            confirmed: None,
        };
        save(&self.node_path(), &node)?;
        self.launch(running, host, node, Some(join.pre_auth_key()))
            .await
    }

    async fn launch(
        &self,
        running: &mut Option<Running>,
        host: &Host,
        mut node: Node,
        key: Option<&str>,
    ) -> Result<(), RpcError> {
        let path = self.state.join("mesh-host");
        crate::paths::create_private_dir(&path).map_err(unavailable)?;
        let bin = std::env::var_os("DDG_MESH_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("ddg-mesh{}", std::env::consts::EXE_SUFFIX)));
        let state_key = host
            .mesh_state_key(node.organization_id, node.machine_id, node.mesh_node_id)
            .await
            .map_err(unavailable)?;
        let bootstrap = bootstrap_line(key.unwrap_or_default(), &state_key.to_hex())?;
        drop(state_key);
        let socket = self.socket();
        let mut cmd = Command::new(bin);
        cmd.arg("host-serve")
            .arg("--run-dir")
            .arg(&self.run)
            .arg("--state-dir")
            .arg(path)
            .arg("--organization-id")
            .arg(node.organization_id.to_string())
            .arg("--machine-id")
            .arg(node.machine_id.to_string())
            .arg("--mesh-node-id")
            .arg(node.mesh_node_id.to_string())
            .arg("--control-url")
            .arg(&node.control_url)
            .arg("--hostname")
            .arg(format!("ddg-{}", node.mesh_node_id))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env_clear()
            .env("TS_LOGS_DIR", self.state.join("mesh-host"));
        for name in [
            "HOME",
            "USERPROFILE",
            "SYSTEMROOT",
            "TMPDIR",
            "TEMP",
            "TMP",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let mut child = cmd.spawn().map_err(unavailable)?;
        let mut stdin = child.stdin.take().ok_or_else(|| unavailable("missing bootstrap pipe"))?;
        stdin.write_all(&bootstrap).await.map_err(unavailable)?;
        stdin.flush().await.map_err(unavailable)?;
        drop(stdin); // EOF completes the bootstrap protocol.
        drop(bootstrap);
        let (lease_tx, lease_status) = tokio::sync::watch::channel(Value::Null);
        *running = Some(Running {
            child,
            boot: String::new(),
            lease: tokio::spawn(async { Ok(()) }),
            published_revision: 0,
            lease_status,
        });
        let mut rejected = None;
        let result = async {
            let status = tokio::time::timeout(Duration::from_secs(120), async {
                loop {
                    if let Ok(status) = mesh::call::<Value>(&socket, "status", json!({})).await {
                        return Ok(status);
                    }
                    if running
                        .as_mut()
                        .unwrap()
                        .child
                        .try_wait()
                        .map_err(unavailable)?
                        .is_some()
                    {
                        return Err(unavailable("sidecar exited"));
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .map_err(unavailable)??;
            let boot = status["hostBootId"]
                .as_str()
                .ok_or_else(|| unavailable("invalid status"))?;
            let public_key = status["node"]["nodePublicKey"]
                .as_str()
                .ok_or_else(|| unavailable("missing mesh key"))?;
            let ip = status["node"]["meshIp"]
                .as_str()
                .ok_or_else(|| unavailable("missing mesh IP"))?;
            let credential = host
                .mesh_credential(node.machine_id)
                .await
                .map_err(unavailable)?;
            let confirmed = match credential.confirm(node.mesh_node_id, public_key).await {
                Ok(confirmed) => confirmed,
                Err(
                    error @ ddg_agents_cloud::Error::Api {
                        code:
                            ddg_agents_cloud::ApiCode::MeshNodeNotFound
                            | ddg_agents_cloud::ApiCode::MeshNodeNotJoining
                            | ddg_agents_cloud::ApiCode::MeshPromotionRevoked,
                        ..
                    },
                ) => {
                    // A definitive rejection must not keep retrying the pending state file.
                    let state = self
                        .state
                        .join("mesh-host")
                        .join(node.mesh_node_id.to_string());
                    rejected = Some(state);
                    return Err(unavailable(error));
                }
                Err(error) => return Err(unavailable(error)),
            };
            if confirmed.mesh_node_id != node.mesh_node_id
                || confirmed.node_public_key != public_key
                || confirmed.mesh_ip.to_string() != ip
            {
                return Err(unavailable("mesh identity mismatch"));
            }
            node.confirmed = Some(confirmed);
            save(&self.node_path(), &node)?;
            let routes = self.routes()?;
            self.sync_local_routes(boot, &routes).await?;
            let published =
                routes.snapshot_revision != 0 && credential.routes(&routes).await.is_ok();
            self.gate(boot, true).await?;
            let host = host.clone();
            let running = running.as_mut().unwrap();
            running.boot = boot.into();
            if published {
                running.published_revision = routes.snapshot_revision;
            }
            running.lease = tokio::spawn(async move {
                crate::mesh_lease::run(&socket, &host, node.machine_id, node.mesh_node_id, lease_tx)
                    .await
            });
            Ok(())
        }
        .await;
        if result.is_err() {
            self.stop(running).await?;
            if let Some(state) = rejected
                && state.is_dir()
            {
                std::fs::remove_dir_all(state).map_err(unavailable)?;
            }
        }
        result
    }

    async fn gate(&self, boot: &str, enabled: bool) -> Result<(), RpcError> {
        if mesh::call::<bool>(
            &self.socket(),
            "set_remote_access",
            json!({"hostBootId":boot,"enabled":enabled}),
        )
        .await
        .map_err(unavailable)?
        {
            Ok(())
        } else {
            Err(unavailable("gate rejected"))
        }
    }

    fn routes(&self) -> Result<RouteSnapshot, RpcError> {
        Ok(read(&self.route_path())?.unwrap_or(RouteSnapshot {
            snapshot_revision: 0,
            routes: vec![],
        }))
    }

    async fn sync_local_routes(&self, boot: &str, routes: &RouteSnapshot) -> Result<(), RpcError> {
        if routes.snapshot_revision == 0 {
            return Ok(());
        }
        {
            let projected: Vec<_> = routes.routes.iter().map(|r| json!({"exposureId":r.exposure_id,"routeSlug":r.route_slug,"protocol":r.protocol,"targetPort":r.target_port,"enabled":r.enabled})).collect();
            if !mesh::call::<bool>(&self.socket(), "sync_routes", json!({"hostBootId":boot,"snapshotRevision":routes.snapshot_revision,"routes":projected})).await.map_err(unavailable)? {
                return Err(unavailable("routes rejected"));
            }
        }
        Ok(())
    }

    pub async fn request(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let mut running = self
            .running
            .try_lock()
            .map_err(|_| crate::admin::draining())?;
        match method {
            "mesh.status" => {
                let node = read::<Node>(&self.node_path())?.and_then(|n| n.confirmed);
                let status = if running.is_some() {
                    Some(
                        mesh::call::<Value>(&self.socket(), "status", json!({}))
                            .await
                            .map_err(unavailable)?,
                    )
                } else {
                    None
                };
                Ok(
                    json!({"enabled": read::<bool>(&self.enabled_path())?.unwrap_or(false), "node":node,"sidecar":status,"routeRevision":self.routes()?.snapshot_revision,"publishedRevision":running.as_ref().map(|r| r.published_revision),"lease":running.as_ref().map(|r| r.lease_status.borrow().clone())}),
                )
            }
            "mesh.enable" => {
                let origin = params["cloudOrigin"]
                    .as_str()
                    .ok_or_else(|| RpcError::invalid_params("cloudOrigin required"))?;
                let host = self.host(origin).await?;
                let Some(LocalEnrollment::Enrolled(reg)) =
                    host.local_enrollment().await.map_err(unavailable)?
                else {
                    return Err(unavailable("host is not enrolled"));
                };
                if running.as_ref().is_some_and(|r| !r.lease.is_finished()) {
                    return Ok(json!({"enabled": true}));
                }
                self.stop(&mut running).await?;
                let origin = Origin::parse(origin).map_err(unavailable)?;
                self.enroll(
                    &mut running,
                    &host,
                    origin.as_str().into(),
                    reg.machine_id,
                    reg.organization_id,
                )
                .await?;
                if let Err(e) = save(&self.enabled_path(), &true) {
                    self.stop(&mut running).await?;
                    return Err(e);
                }
                Ok(json!({"enabled": true}))
            }
            "mesh.disable" => {
                save(&self.enabled_path(), &false)?;
                self.stop(&mut running).await?;
                Ok(json!({"enabled": false}))
            }
            "mesh.routes_list" => Ok(json!(self.routes()?)),
            "mesh.expose" | "mesh.unexpose" | "mesh.route_enabled" => {
                let mut routes = self.routes()?;
                let slug = params["slug"]
                    .as_str()
                    .filter(|s| valid_slug(s))
                    .ok_or_else(|| RpcError::invalid_params("invalid route slug"))?;
                let existing = routes.routes.iter().position(|r| r.route_slug == slug);
                match method {
                    "mesh.expose" => {
                        if existing.is_some() || routes.routes.len() >= 32 {
                            return Err(RpcError::invalid_params(
                                "duplicate route or allowlist full",
                            ));
                        }
                        let protocol: Protocol = serde_json::from_value(params["protocol"].clone())
                            .map_err(|_| RpcError::invalid_params("invalid protocol"))?;
                        let target_port = params["port"]
                            .as_u64()
                            .and_then(|p| u16::try_from(p).ok())
                            .filter(|p| *p != 0)
                            .ok_or_else(|| RpcError::invalid_params("invalid port"))?;
                        let label = params["label"].as_str().unwrap_or(slug);
                        if label.encode_utf16().count() > 80 {
                            return Err(RpcError::invalid_params("invalid label"));
                        }
                        routes.routes.push(Route {
                            exposure_id: Uuid::new_v4(),
                            route_slug: slug.into(),
                            label: label.into(),
                            protocol,
                            target_port,
                            enabled: true,
                        });
                    }
                    "mesh.unexpose" => {
                        routes.routes.remove(
                            existing.ok_or_else(|| RpcError::not_found("route not found"))?,
                        );
                    }
                    _ => {
                        routes.routes
                            [existing.ok_or_else(|| RpcError::not_found("route not found"))?]
                        .enabled = params["enabled"]
                            .as_bool()
                            .ok_or_else(|| RpcError::invalid_params("enabled required"))?;
                    }
                }
                routes.snapshot_revision = routes
                    .snapshot_revision
                    .checked_add(1)
                    .ok_or_else(|| unavailable("revision exhausted"))?;
                save(&self.route_path(), &routes)?;
                if let Some(sidecar) = running.as_ref()
                    && let Err(err) = self.sync_local_routes(&sidecar.boot, &routes).await
                {
                    self.stop(&mut running).await?;
                    return Err(err);
                }
                if let Some(node) = read::<Node>(&self.node_path())? {
                    let host = self.host(&node.origin).await?;
                    let credential = host
                        .mesh_credential(node.machine_id)
                        .await
                        .map_err(unavailable)?;
                    if credential.routes(&routes).await.is_ok()
                        && let Some(sidecar) = running.as_mut()
                    {
                        sidecar.published_revision = routes.snapshot_revision;
                    }
                }
                let mut response = json!(routes);
                response["publicationPending"] = json!(
                    running
                        .as_ref()
                        .is_none_or(|r| r.published_revision < routes.snapshot_revision)
                );
                Ok(response)
            }
            _ => Err(RpcError::not_found("unknown mesh method")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_is_exactly_one_json_line() {
        let state_key = "ab".repeat(32);
        for auth_key in ["", "fixture\nkey"] {
            let wire = bootstrap_line(auth_key, &state_key).unwrap();
            assert_eq!(wire.last(), Some(&b'\n'));
            assert_eq!(wire.iter().filter(|&&b| b == b'\n').count(), 1);
            assert_eq!(serde_json::from_slice::<Value>(&wire).unwrap(), json!({"authKey":auth_key,"stateKey":state_key}));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn route_publication_retries_the_unacknowledged_revision() {
        use crate::cloud_worker::tests::{fixture_dir, reply, seed_enrollment};
        let dir = fixture_dir();
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = Host::new(
            Client::new(Origin::parse(&format!("http://{}", http.local_addr().unwrap())).unwrap())
                .unwrap(),
            Store::fixture(dir.path().canonicalize().unwrap()),
            "fixture-host",
        )
        .unwrap();
        let machine = Uuid::from_u128(1);
        seed_enrollment(&host, &http, machine).await;
        let snapshot = RouteSnapshot {
            snapshot_revision: 7,
            routes: vec![],
        };
        let mut applied = 6;
        for (status, body, succeeds) in [
            (
                "503 Service Unavailable",
                json!({"code":"mesh_control_not_ready"}),
                false,
            ),
            ("200 OK", json!({"snapshotRevision":7,"routes":[]}), true),
        ] {
            let (result, ()) = tokio::join!(
                publish_routes(&host, machine, &snapshot, &mut applied),
                reply(&http, "PUT /v1/host/mesh/routes", status, body)
            );
            assert_eq!(result.is_ok(), succeeds);
            assert_eq!(applied, if succeeds { 7 } else { 6 });
        }
        publish_routes(&host, machine, &snapshot, &mut applied)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn local_allowlist_replaces_exposure_and_keeps_revision_across_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_owned();
        let supervisor = MeshSupervisor::start(dir.clone(), dir, "fixture".into());
        // Let the no-op startup resume finish before exercising the admin gate.
        supervisor.resume().await.unwrap();
        let expose = || json!({"slug":"web","port":5173,"protocol":"http"});
        let first = supervisor.request("mesh.expose", &expose()).await.unwrap();
        let mut paused = supervisor.pause().await.unwrap();
        assert!(
            supervisor
                .request("mesh.unexpose", &json!({"slug":"web"}))
                .await
                .is_err()
        );
        paused.handed_off();
        drop(paused);
        let second = supervisor
            .request("mesh.unexpose", &json!({"slug":"web"}))
            .await
            .unwrap();
        let third = supervisor.request("mesh.expose", &expose()).await.unwrap();
        assert_eq!(first["snapshotRevision"], 1);
        assert_eq!(second["snapshotRevision"], 2);
        assert_eq!(third["snapshotRevision"], 3);
        assert_ne!(
            first["routes"][0]["exposureId"],
            third["routes"][0]["exposureId"]
        );
    }
}

fn valid_slug(s: &str) -> bool {
    (1..=16).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
