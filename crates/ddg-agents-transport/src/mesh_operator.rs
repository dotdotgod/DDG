//! Operator session orchestration over the shared local sidecar.
use crate::{
    HostProfile, HostTransport,
    mesh::{self, OperatorDial, Scope},
};
use ddg_agents_cloud::{
    auth::{Operator, Organization},
    enrollment::Machine,
    mesh::{ConfirmedNode, Observation, Protocol},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub daemon_boot_id: String,
    pub epoch: u64,
    pub state: String,
    pub has_active_org: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Cloud(#[from] ddg_agents_cloud::Error),
    #[error(transparent)]
    Ipc(#[from] mesh::Error),
    #[error("machine is not ready for Cloud mesh")]
    NotReady,
    #[error("mesh selection storage unavailable")]
    Storage,
    #[error("mesh operator sidecar: {0}")]
    Startup(&'static str),
    #[error("join_pending_retry_after_expiry: retry in {seconds} seconds")]
    JoinPendingRetryAfterExpiry { seconds: u64 },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Selection {
    pub scope: Scope,
    pub org_kind: String,
    pub organization_name: String,
    pub node: Option<BoundNode>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BoundNode {
    mesh_node_id: String,
    control_url: String,
    pub confirmed: Option<ConfirmedNode>,
}

pub struct MeshOperator {
    operator: Operator,
    socket: PathBuf,
    state: PathBuf,
}

const JOIN_RETRY_SECONDS: u64 = 120 + 15;

fn join_clock() -> Result<u64, Error> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| Error::Storage)
}

fn check_join_deadline(now: u64, until: u64) -> Result<(), Error> {
    if now >= until {
        Ok(())
    } else {
        Err(Error::JoinPendingRetryAfterExpiry {
            seconds: until - now,
        })
    }
}

#[cfg(test)]
#[test]
fn join_retry_waits_for_key_expiry_and_sweep() {
    assert_eq!(JOIN_RETRY_SECONDS, 135);
    assert!(matches!(
        check_join_deadline(134, 135),
        Err(Error::JoinPendingRetryAfterExpiry { seconds: 1 })
    ));
    assert!(check_join_deadline(135, 135).is_ok());
}

fn operator_bin(
    override_bin: Option<&OsStr>,
    current_exe: Option<&Path>,
    path: Option<&OsStr>,
) -> Result<PathBuf, Error> {
    use ddg_agents_os::shell::find_executable_in_path;

    if let Some(bin) = override_bin {
        let bin = Path::new(bin);
        return if bin.file_name() == Some(bin.as_os_str()) {
            bin.to_str()
                .and_then(|name| find_executable_in_path(name, path))
        } else {
            std::path::absolute(bin).ok().filter(|bin| bin.is_file())
        }
        .ok_or(Error::Startup("DDG_MESH_BIN does not resolve to a file"));
    }
    let name = format!("ddg-mesh{}", std::env::consts::EXE_SUFFIX);
    current_exe
        .and_then(Path::parent)
        .filter(|dir| dir.is_absolute())
        .and_then(|dir| find_executable_in_path(&name, Some(dir.as_os_str())))
        .or_else(|| find_executable_in_path(&name, path))
        .ok_or(Error::Startup(
            "ddg-mesh not found beside the executable or on PATH; set DDG_MESH_BIN",
        ))
}

impl MeshOperator {
    pub fn new(operator: Operator, run: PathBuf, state: PathBuf) -> Self {
        Self {
            operator,
            socket: run.join("mesh-operator.sock"),
            state,
        }
    }

    async fn ensure_running(&self) -> Result<Status, Error> {
        match self.status().await {
            Ok(status) => return Ok(status),
            Err(Error::Ipc(mesh::Error::Unavailable)) => {}
            Err(error) => return Err(error),
        }
        let run = self.socket.parent().ok_or(Error::Storage)?;
        ddg_agents_os::fs::ensure_private_dir(run).map_err(|_| Error::Storage)?;
        ddg_agents_os::fs::ensure_private_dir(&self.state).map_err(|_| Error::Storage)?;
        let node_state = self.state.join("mesh-operator");
        ddg_agents_os::fs::ensure_private_dir(&node_state).map_err(|_| Error::Storage)?;
        let _lock = ddg_agents_os::lock::FileLock::try_lock_exclusive(
            &run.join("mesh-operator-start.lock"),
        )
        .map_err(|_| mesh::Error::Unavailable)?;
        match self.status().await {
            Ok(status) => return Ok(status),
            Err(Error::Ipc(mesh::Error::Unavailable)) => {}
            Err(error) => return Err(error),
        }
        // Spawn an absolute path; the sidecar must not inherit the search PATH.
        let bin = operator_bin(
            std::env::var_os("DDG_MESH_BIN").as_deref(),
            std::env::current_exe()
                .and_then(std::fs::canonicalize)
                .ok()
                .as_deref(),
            std::env::var_os("PATH").as_deref(),
        )?;
        let mut command = std::process::Command::new(bin);
        command
            .arg("operator-serve")
            .arg("--run-dir")
            .arg(run)
            .arg("--state-dir")
            .arg(&node_state)
            .env_clear()
            .env("TS_LOGS_DIR", &node_state)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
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
                command.env(name, value);
            }
        }
        let mut child = ddg_agents_os::process::spawn_detached(command)
            .map_err(|_| Error::Startup("could not launch ddg-mesh"))?;
        let result = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match self.status().await {
                    Ok(status) => return Ok(status),
                    Err(Error::Ipc(mesh::Error::Unavailable)) => {}
                    Err(error) => return Err(error),
                }
                if child
                    .try_wait()
                    .map_err(|_| Error::Startup("could not check ddg-mesh process"))?
                    .is_some()
                {
                    return Err(Error::Startup("ddg-mesh exited before becoming ready"));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or(Err(Error::Startup("timed out waiting for ddg-mesh")));
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    pub async fn status(&self) -> Result<Status, Error> {
        Ok(mesh::call(&self.socket, "status", json!({})).await?)
    }

    fn selection_path(&self, session: &ddg_agents_cloud::auth::Session) -> PathBuf {
        self.state.join(format!(
            "mesh-selection-{}-{}.json",
            self.operator.client().origin().key(),
            session.session_id
        ))
    }

    fn load(&self, session: &ddg_agents_cloud::auth::Session) -> Result<Option<Selection>, Error> {
        match std::fs::read(self.selection_path(session)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Storage),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Error::Storage),
        }
    }

    fn save(
        &self,
        session: &ddg_agents_cloud::auth::Session,
        selection: &Selection,
    ) -> Result<(), Error> {
        let bytes = serde_json::to_vec(selection).map_err(|_| Error::Storage)?;
        ddg_agents_os::fs::write_atomic(&self.selection_path(session), &bytes)
            .map_err(|_| Error::Storage)
    }

    fn current(selection: &Selection, status: &Status) -> bool {
        selection.scope.daemon_boot_id == status.daemon_boot_id
            && selection.scope.epoch == status.epoch
            && status.has_active_org
            && (status.state == "active" && selection.org_kind == "personal"
                || status.state == "inactive_team_org" && selection.org_kind == "team")
    }

    fn active_path(&self) -> PathBuf {
        self.state.join("mesh-active-org.json")
    }

    fn load_active(&self) -> Result<Option<Selection>, Error> {
        match std::fs::read(self.active_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Storage),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Error::Storage),
        }
    }

    fn lock_selection(&self) -> Result<ddg_agents_os::lock::FileLock, Error> {
        ddg_agents_os::fs::ensure_private_dir(&self.state).map_err(|_| Error::Storage)?;
        ddg_agents_os::lock::FileLock::try_lock_exclusive(&self.state.join("mesh-selection.lock"))
            .map_err(|_| mesh::Error::Unavailable.into())
    }

    pub async fn selection(&self) -> Result<Option<Selection>, Error> {
        let session = self.operator.session().await?;
        let previous = self.load(&session)?;
        let Some(mut shared) = self.load_active()? else {
            return Ok(None);
        };
        let status = self.status().await?;
        if !Self::current(&shared, &status)
            || shared.scope.account_id != session.account.user_id.to_string()
            || shared.scope.cloud_origin != self.operator.client().origin().as_str()
        {
            return Err(mesh::Error::Stale.into());
        }
        shared.scope.operator_session_id = session.session_id.to_string();
        if let Some(previous) = previous {
            if !Self::current(&previous, &status) {
                return Err(mesh::Error::Stale.into());
            }
            shared.node = previous.node;
        }
        Ok(Some(shared))
    }

    /// Auto-select Personal only when there is no conflicting shared context.
    pub async fn personal_selection(&self, org: &Organization) -> Result<Selection, Error> {
        if org.kind != "personal" {
            return Err(Error::NotReady);
        }
        let session = self.operator.session().await?;
        let target = self.requested_selection(&session, org);
        // Serialize with explicit switches through IPC and shared-file publication.
        let _lock = self.lock_selection()?;
        let shared = self.load_active()?;
        if shared.as_ref().is_some_and(|s| !same_org(s, &target)) {
            return Err(mesh::Error::Stale.into());
        }
        let node = personal_node(&target, shared.as_ref(), self.load(&session)?)?;
        let status = self.ensure_running().await?;
        match personal_action(shared.as_ref(), &status)? {
            PersonalAction::Reuse => {
                let mut selected = shared.ok_or(mesh::Error::Stale)?;
                selected.node = node;
                selected.scope.operator_session_id = target.scope.operator_session_id;
                Ok(selected)
            }
            PersonalAction::Select => {
                let mut target = target;
                target.node = node;
                // Local activation did not survive the daemon restart.
                if let Some(node) = &mut target.node {
                    node.confirmed = None;
                }
                self.publish_switch(&session, target, status).await
            }
        }
    }

    pub async fn switch(&self, org: &Organization) -> Result<Selection, Error> {
        let session = self.operator.session().await?;
        let lock = self.lock_selection()?;
        let status = self.ensure_running().await?;
        let previous = self.load(&session)?;
        if let Ok(Some(current)) = self.selection().await
            && current.scope.organization_id == org.id.to_string()
        {
            return Ok(current);
        }
        if let Some(prev) = &previous
            && Self::current(prev, &status)
            && prev.scope.organization_id == org.id.to_string()
        {
            return Ok(prev.clone());
        }
        let selection = self
            .publish_switch(&session, self.requested_selection(&session, org), status)
            .await?;
        drop(lock);
        if let Some(prev) = previous
            && let Some(node) = prev.node
        {
            self.operator
                .mesh_leave(
                    prev.scope
                        .organization_id
                        .parse()
                        .map_err(|_| Error::Storage)?,
                    session.session_id,
                    node.mesh_node_id.parse().map_err(|_| Error::Storage)?,
                )
                .await?;
        }
        Ok(selection)
    }

    fn requested_selection(
        &self,
        session: &ddg_agents_cloud::auth::Session,
        org: &Organization,
    ) -> Selection {
        Selection {
            scope: Scope {
                daemon_boot_id: String::new(),
                epoch: 0,
                cloud_origin: self.operator.client().origin().as_str().into(),
                account_id: session.account.user_id.to_string(),
                organization_id: org.id.to_string(),
                operator_session_id: session.session_id.to_string(),
            },
            org_kind: org.kind.clone(),
            organization_name: org.display_name.clone(),
            node: None,
        }
    }

    async fn publish_switch(
        &self,
        session: &ddg_agents_cloud::auth::Session,
        mut selection: Selection,
        status: Status,
    ) -> Result<Selection, Error> {
        let status: Status = mesh::call(&self.socket, "switch_org", json!({
            "expectedDaemonBootId": status.daemon_boot_id, "expectedEpoch": status.epoch,
            "cloudOrigin": selection.scope.cloud_origin, "accountId": selection.scope.account_id,
            "organizationId": selection.scope.organization_id, "orgKind": selection.org_kind,
        })).await?;
        selection.scope.daemon_boot_id = status.daemon_boot_id;
        selection.scope.epoch = status.epoch;
        let mut shared = selection.clone();
        shared.scope.operator_session_id.clear();
        shared.node = None;
        ddg_agents_os::fs::write_atomic(
            &self.active_path(),
            &serde_json::to_vec(&shared).map_err(|_| Error::Storage)?,
        )
        .map_err(|_| Error::Storage)?;
        self.save(session, &selection)?;
        Ok(selection)
    }

    pub async fn inventory(&self, selection: &Selection) -> Result<Vec<Machine>, Error> {
        if selection.org_kind != "personal" {
            return Ok(vec![]);
        }
        let machines = self
            .operator
            .machines(
                selection
                    .scope
                    .organization_id
                    .parse()
                    .map_err(|_| Error::Storage)?,
            )
            .await?;
        if !Self::current(selection, &self.status().await?) {
            return Err(mesh::Error::Stale.into());
        }
        Ok(machines)
    }

    pub async fn activate(
        &self,
        mut selection: Selection,
        label: &str,
    ) -> Result<Selection, Error> {
        let session = self.operator.session().await?;
        if session.session_id.to_string() != selection.scope.operator_session_id
            || !Self::current(&selection, &self.status().await?)
        {
            return Err(mesh::Error::Stale.into());
        }
        if selection.org_kind != "personal" {
            return Err(Error::NotReady);
        }
        let org = selection
            .scope
            .organization_id
            .parse()
            .map_err(|_| Error::Storage)?;
        // Re-read the durable attempt before starting another join in this epoch.
        if let Some(saved) = self.load(&session)?
            && saved.scope.daemon_boot_id == selection.scope.daemon_boot_id
            && saved.scope.epoch == selection.scope.epoch
        {
            selection.node = saved.node;
        }
        let mut join = None;
        if selection.node.is_none() {
            let pending = self
                .selection_path(&session)
                .with_extension(format!("{org}.join-pending"));
            let _lock =
                ddg_agents_os::lock::FileLock::try_lock_exclusive(&pending.with_extension("lock"))
                    .map_err(|_| mesh::Error::Unavailable)?;
            if let Some(saved) = self.load(&session)?.filter(|s| {
                s.scope.daemon_boot_id == selection.scope.daemon_boot_id
                    && s.scope.epoch == selection.scope.epoch
                    && s.scope.organization_id == selection.scope.organization_id
            }) && saved.node.is_some()
            {
                selection.node = saved.node;
            } else {
                let response = self
                    .join_after_expiry(&pending, org, session.session_id, label)
                    .await?;
                selection.node = Some(BoundNode {
                    mesh_node_id: response.mesh_node_id.to_string(),
                    control_url: response.control_url.clone(),
                    confirmed: None,
                });
                self.save(&session, &selection)?;
                std::fs::remove_file(&pending).map_err(|_| Error::Storage)?;
                join = Some(response);
            }
        }
        let node = selection.node.as_mut().ok_or(Error::NotReady)?;
        let id = node.mesh_node_id.parse().map_err(|_| Error::Storage)?;
        let mut params = json!(&selection.scope);
        params["meshNodeId"] = json!(node.mesh_node_id);
        params["controlUrl"] = json!(node.control_url);
        params["hostname"] = json!(format!("ddg-{}", node.mesh_node_id));
        params["authKey"] = json!(join.as_ref().map_or("", |j| j.pre_auth_key()));
        params["stateKey"] = json!(
            self.operator
                .mesh_state_key(session.account.user_id, org, session.session_id, id)
                .await?
                .to_hex()
                .as_str()
        );
        let (info, _) = mesh::open::<Value>(
            &self.socket,
            "bind_session",
            params,
            Duration::from_secs(32),
        )
        .await?;
        let key = info["nodePublicKey"].as_str().ok_or(mesh::Error::Invalid)?;
        let confirmed = match self
            .operator
            .mesh_confirm(org, session.session_id, id, key)
            .await
        {
            Ok(node) => node,
            Err(
                error @ ddg_agents_cloud::Error::Api {
                    code:
                        ddg_agents_cloud::ApiCode::MeshNodeNotFound
                        | ddg_agents_cloud::ApiCode::MeshNodeNotJoining
                        | ddg_agents_cloud::ApiCode::MeshPromotionRevoked,
                    ..
                },
            ) => {
                self.deactivate(&selection).await?;
                selection.node = None;
                self.save(&session, &selection)?;
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        };
        if confirmed.mesh_node_id != id
            || confirmed.node_public_key != key
            || info["meshIp"] != json!(confirmed.mesh_ip)
        {
            return Err(mesh::Error::Denied.into());
        }
        node.confirmed = Some(confirmed);
        self.save(&session, &selection)?;
        self.ack(&selection, "activate_session").await?;
        Ok(selection)
    }

    async fn join_after_expiry(
        &self,
        pending: &std::path::Path,
        org: uuid::Uuid,
        session: uuid::Uuid,
        label: &str,
    ) -> Result<ddg_agents_cloud::mesh::Join, Error> {
        let now = join_clock()?;
        match std::fs::read_to_string(pending) {
            Ok(until) => check_join_deadline(now, until.parse().map_err(|_| Error::Storage)?)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(Error::Storage),
        }
        // Record before sending so a process exit after Cloud commits also waits.
        let set_deadline = || -> Result<(), Error> {
            let deadline = join_clock()? + JOIN_RETRY_SECONDS;
            ddg_agents_os::fs::write_atomic(pending, deadline.to_string().as_bytes())
                .map_err(|_| Error::Storage)
        };
        set_deadline()?;
        let result = self.operator.mesh_join(org, session, label).await;
        match result {
            Err(ddg_agents_cloud::Error::Transport | ddg_agents_cloud::Error::Protocol)
            | Err(ddg_agents_cloud::Error::Api {
                status: 409,
                code: ddg_agents_cloud::ApiCode::MeshNodeExists,
            }) => {
                set_deadline()?;
                Err(Error::JoinPendingRetryAfterExpiry {
                    seconds: JOIN_RETRY_SECONDS,
                })
            }
            Ok(join) => Ok(join),
            Err(error) => {
                std::fs::remove_file(pending).map_err(|_| Error::Storage)?;
                Err(error.into())
            }
        }
    }

    pub async fn leave_current(&self) -> Result<(), Error> {
        let session = self.operator.session().await?;
        if let Some(selection) = self.load(&session)?
            && let Some(node) = &selection.node
        {
            if Self::current(&selection, &self.status().await?) {
                self.deactivate(&selection).await?;
            }
            self.operator
                .mesh_leave(
                    selection
                        .scope
                        .organization_id
                        .parse()
                        .map_err(|_| Error::Storage)?,
                    session.session_id,
                    node.mesh_node_id.parse().map_err(|_| Error::Storage)?,
                )
                .await?;
            std::fs::remove_file(self.selection_path(&session)).map_err(|_| Error::Storage)?;
        }
        Ok(())
    }

    async fn ack(&self, selection: &Selection, method: &str) -> Result<(), Error> {
        if mesh::call::<bool>(&self.socket, method, json!(&selection.scope)).await? {
            Ok(())
        } else {
            Err(mesh::Error::Denied.into())
        }
    }

    pub async fn deactivate(&self, selection: &Selection) -> Result<(), Error> {
        self.ack(selection, "deactivate_session").await
    }

    pub fn dial(
        &self,
        selection: &Selection,
        machine: &Machine,
    ) -> Result<(HostProfile, OperatorDial), Error> {
        let mesh = machine.mesh.as_ref().ok_or(Error::NotReady)?;
        let target_mesh_node_id = mesh.mesh_node_id.ok_or(Error::NotReady)?.to_string();
        target(selection, machine)?;
        let profile = HostProfile {
            id: machine.machine_id.to_string(),
            label: machine.display_name.clone(),
            expected_host_id: Some(machine.host_id.clone()),
            transport: HostTransport::CloudMesh {
                cloud_origin: selection.scope.cloud_origin.clone(),
                organization_id: selection.scope.organization_id.clone(),
                machine_id: machine.machine_id.to_string(),
                headscale_node_id: mesh.headscale_node_id.clone().ok_or(Error::NotReady)?,
                node_public_key: mesh.node_public_key.clone().ok_or(Error::NotReady)?,
                mesh_ip: mesh.mesh_ip.ok_or(Error::NotReady)?,
            },
        };
        Ok((
            profile,
            OperatorDial {
                socket: self.socket.clone(),
                scope: selection.scope.clone(),
                target_mesh_node_id,
            },
        ))
    }

    pub async fn sync_routes(
        &self,
        selection: &Selection,
        machines: &[Machine],
    ) -> Result<BTreeMap<String, String>, Error> {
        let mut routes = vec![];
        for machine in machines {
            let Ok(target) = target(selection, machine) else {
                continue;
            };
            for route in machine
                .mesh
                .iter()
                .flat_map(|m| &m.routes)
                .filter(|r| r.route.enabled && r.route.protocol == Protocol::Http)
            {
                routes.push(binding(route, &target));
            }
        }
        let mut params = json!(&selection.scope);
        params["routes"] = json!(routes);
        Ok(mesh::call(&self.socket, "sync_routes", params).await?)
    }

    pub async fn forward(
        &self,
        selection: &Selection,
        machine: &Machine,
        slug: &str,
        port: u16,
    ) -> Result<(Value, tokio::io::BufReader<ddg_agents_os::ipc::AsyncStream>), Error> {
        let target = target(selection, machine)?;
        let route = machine
            .mesh
            .iter()
            .flat_map(|m| &m.routes)
            .find(|r| r.route.enabled && r.route.route_slug == slug)
            .ok_or(Error::NotReady)?;
        let mut params = json!(&selection.scope);
        params["route"] = binding(route, &target);
        params["localPort"] = json!(port);
        Ok(mesh::open(
            &self.socket,
            "forward_start",
            params,
            Duration::from_secs(2),
        )
        .await?)
    }

    pub async fn report_events(&self, selection: &Selection) -> Result<(), Error> {
        let org = selection
            .scope
            .organization_id
            .parse()
            .map_err(|_| Error::Storage)?;
        let session = selection
            .scope
            .operator_session_id
            .parse()
            .map_err(|_| Error::Storage)?;
        let id = selection
            .node
            .as_ref()
            .and_then(|n| n.confirmed.as_ref())
            .ok_or(Error::NotReady)?
            .mesh_node_id;
        let (ok, mut events) = mesh::open::<bool>(
            &self.socket,
            "subscribe_events",
            json!(&selection.scope),
            Duration::from_secs(2),
        )
        .await?;
        if !ok {
            return Err(mesh::Error::Denied.into());
        }
        while let Some(event) = mesh::event::<Value>(&mut events).await? {
            if event["observerSessionId"] != json!(session) {
                return Err(mesh::Error::Denied.into());
            }
            let observation: Observation =
                serde_json::from_value(event).map_err(|_| mesh::Error::Invalid)?;
            if observation.observer_mesh_node_id != id {
                return Err(mesh::Error::Denied.into());
            }
            if let Err(error) = self.operator.mesh_observe(org, session, &observation).await {
                use ddg_agents_cloud::{ApiCode, Error::*};
                if matches!(
                    error,
                    SignedOut
                        | ReauthRequired
                        | Api {
                            status: 401,
                            code: ApiCode::SessionRevoked
                                | ApiCode::SessionExpired
                                | ApiCode::TokenReuse
                        }
                ) {
                    self.deactivate(selection).await?;
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }
}

fn same_org(a: &Selection, b: &Selection) -> bool {
    a.scope.cloud_origin == b.scope.cloud_origin
        && a.scope.account_id == b.scope.account_id
        && a.scope.organization_id == b.scope.organization_id
        && a.org_kind == b.org_kind
}

fn personal_node(
    target: &Selection,
    shared: Option<&Selection>,
    previous: Option<Selection>,
) -> Result<Option<BoundNode>, Error> {
    let Some(previous) = previous else {
        return Ok(None);
    };
    let shared = shared.ok_or(mesh::Error::Stale)?;
    // A mismatched saved selection is not a new session: joining could duplicate its node.
    if !same_org(&previous, target)
        || previous.scope.operator_session_id != target.scope.operator_session_id
        || previous.scope.daemon_boot_id != shared.scope.daemon_boot_id
        || previous.scope.epoch != shared.scope.epoch
    {
        return Err(mesh::Error::Stale.into());
    }
    Ok(previous.node)
}

enum PersonalAction {
    Reuse,
    Select,
}

fn personal_action(shared: Option<&Selection>, status: &Status) -> Result<PersonalAction, Error> {
    if shared.is_some_and(|s| MeshOperator::current(s, status)) {
        Ok(PersonalAction::Reuse)
    } else if status.state == "inactive"
        && !status.has_active_org
        && status.epoch == 0
        && shared.is_none_or(|s| s.scope.daemon_boot_id != status.daemon_boot_id)
    {
        Ok(PersonalAction::Select)
    } else {
        Err(mesh::Error::Stale.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn personal() -> Selection {
        Selection {
            scope: Scope {
                daemon_boot_id: "old-boot".into(),
                epoch: 3,
                cloud_origin: "https://fixture.invalid".into(),
                account_id: "account".into(),
                organization_id: "org".into(),
                operator_session_id: "native-session".into(),
            },
            org_kind: "personal".into(),
            organization_name: "Personal".into(),
            node: None,
        }
    }

    #[test]
    fn personal_selection_only_creates_on_a_fresh_inactive_boot() {
        let shared = personal();
        let mut status = Status {
            daemon_boot_id: "new-boot".into(),
            epoch: 0,
            state: "inactive".into(),
            has_active_org: false,
        };
        assert!(matches!(
            personal_action(None, &status),
            Ok(PersonalAction::Select)
        ));
        assert!(matches!(
            personal_action(Some(&shared), &status),
            Ok(PersonalAction::Select)
        ));
        let stale = |shared: Option<&Selection>, status: &Status| {
            matches!(
                personal_action(shared, status),
                Err(Error::Ipc(mesh::Error::Stale))
            )
        };
        status.state = "switching".into();
        assert!(stale(Some(&shared), &status));
        status.state = "active".into();
        status.has_active_org = true;
        status.epoch = 3;
        assert!(stale(None, &status));
        assert!(stale(Some(&shared), &status));
        status.daemon_boot_id = shared.scope.daemon_boot_id.clone();
        assert!(matches!(
            personal_action(Some(&shared), &status),
            Ok(PersonalAction::Reuse)
        ));
        status.epoch += 1;
        assert!(stale(Some(&shared), &status));
    }

    #[test]
    fn personal_context_keys_and_node_recovery_are_scoped() {
        let target = personal();
        let mut shared = target.clone();
        shared.scope.operator_session_id.clear();
        let mut previous = target.clone();
        previous.node = Some(BoundNode {
            mesh_node_id: "saved-node".into(),
            control_url: "https://fixture.invalid".into(),
            confirmed: None,
        });
        assert!(same_org(&target, &shared));
        assert_eq!(
            personal_node(&target, Some(&shared), Some(previous.clone()))
                .unwrap()
                .unwrap()
                .mesh_node_id,
            "saved-node"
        );
        assert!(
            personal_node(&target, Some(&shared), None)
                .unwrap()
                .is_none()
        );
        for scope in [
            Scope {
                epoch: previous.scope.epoch - 1,
                ..previous.scope.clone()
            },
            Scope {
                daemon_boot_id: "different-boot".into(),
                ..previous.scope.clone()
            },
            Scope {
                organization_id: "different-org".into(),
                ..previous.scope.clone()
            },
        ] {
            assert!(matches!(
                personal_node(
                    &target,
                    Some(&shared),
                    Some(Selection {
                        scope,
                        ..previous.clone()
                    })
                ),
                Err(Error::Ipc(mesh::Error::Stale))
            ));
        }
        assert!(matches!(
            personal_node(&target, None, Some(previous)),
            Err(Error::Ipc(mesh::Error::Stale))
        ));
        for changed in [
            Scope {
                account_id: "different".into(),
                ..shared.scope.clone()
            },
            Scope {
                organization_id: "different".into(),
                ..shared.scope.clone()
            },
            Scope {
                cloud_origin: "https://different.invalid".into(),
                ..shared.scope.clone()
            },
        ] {
            assert!(!same_org(
                &target,
                &Selection {
                    scope: changed,
                    ..shared.clone()
                }
            ));
        }
        shared.org_kind = "team".into();
        assert!(!same_org(&target, &shared));
    }

    #[test]
    fn operator_binary_resolves_before_env_clear_without_leaking_override() {
        let secret = "/nonexistent/ddg-secret-fixture-path";
        let missing = operator_bin(Some(OsStr::new(secret)), None, None).unwrap_err();
        assert!(missing.to_string().contains("DDG_MESH_BIN"));
        assert!(!missing.to_string().contains(secret));
        assert!(operator_bin(None, None, Some(OsStr::new("."))).is_err());
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap();
        let search_path = std::env::join_paths([dir]).unwrap();
        let resolved = operator_bin(exe.file_name(), None, Some(&search_path)).unwrap();
        assert_eq!(resolved, exe);
        let mut cmd = std::process::Command::new(resolved);
        cmd.env_clear();
        assert!(Path::new(cmd.get_program()).is_absolute());
    }

    #[cfg(unix)]
    #[test]
    fn operator_binary_prefers_override_then_sibling_then_path() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let root = std::env::temp_dir().join(format!("mesh-bin-resolution-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path_dir = root.join("path with spaces");
        fs::create_dir(&path_dir).unwrap();
        let path = std::env::join_paths([&path_dir]).unwrap();
        let app = root.join("ddg");
        let sibling = root.join("ddg-mesh");
        let on_path = path_dir.join("ddg-mesh");
        for bin in [&sibling, &on_path] {
            fs::write(bin, b"fixture").unwrap();
            fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let resolve = |override_bin| operator_bin(override_bin, Some(&app), Some(&path)).unwrap();
        assert_eq!(resolve(Some(on_path.as_os_str())), on_path);
        assert_eq!(resolve(None), sibling);
        fs::remove_file(sibling).unwrap();
        assert_eq!(resolve(None), on_path);
    }
}

fn target(selection: &Selection, machine: &Machine) -> Result<Value, Error> {
    let m = machine
        .mesh
        .as_ref()
        .filter(|m| m.eligible && m.state == "active")
        .ok_or(Error::NotReady)?;
    if machine.organization_id.to_string() != selection.scope.organization_id
        || m.mesh_node_id.is_none()
        || m.headscale_node_id.is_none()
        || m.node_public_key.is_none()
        || m.mesh_ip.is_none()
    {
        return Err(Error::NotReady);
    }
    Ok(
        json!({"machineId":machine.machine_id,"meshNodeId":m.mesh_node_id,"headscaleNodeId":m.headscale_node_id,"nodePublicKey":m.node_public_key,"meshIp":m.mesh_ip}),
    )
}
fn binding(route: &ddg_agents_cloud::mesh::PublishedRoute, target: &Value) -> Value {
    let r = &route.route;
    let mut value = json!({"exposureId":r.exposure_id,"routeSlug":r.route_slug,"protocol":r.protocol,"targetPort":r.target_port,"enabled":r.enabled,"target":target});
    if r.protocol == Protocol::Http {
        value["previewRoutePrefix"] = json!(route.preview_route_prefix);
    }
    value
}
