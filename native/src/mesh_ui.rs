use super::*;
use ddg_agents_cloud::{
    Error as CloudError,
    auth::{Operator, Organization},
    client::Client,
    enrollment::Machine,
    origin::{OperatorKind, resolve_cloud_origin},
    store::Store,
};
use ddg_agents_transport::mesh_operator::{Error as MeshError, MeshOperator, Selection};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProfileSource {
    Manual,
    Cloud,
}

#[derive(Default)]
pub(super) struct MeshUi {
    rows: Vec<Machine>,
    organizations: Vec<Organization>,
    route_edit: Option<(Entity<ModalTextInput>, FocusHandle)>,
    forwards: HashMap<String, (String, tokio::task::AbortHandle)>,
    selection: Option<Selection>,
    banner: Option<String>,
    local: Option<serde_json::Value>,
    local_routes: Vec<ddg_agents_cloud::mesh::Route>,
    busy: bool,
    polling: bool,
    request: u64,
    reporter: Option<tokio::task::AbortHandle>,
    urls: std::collections::BTreeMap<String, String>,
}
impl MeshUi {
    fn begin(&mut self) -> u64 {
        self.request += 1;
        self.busy = true;
        self.request
    }
}
impl Drop for MeshUi {
    fn drop(&mut self) {
        for (_, task) in self.forwards.drain().map(|(_, v)| v) {
            task.abort();
        }
        if let Some(task) = self.reporter.take() {
            task.abort();
        }
    }
}

async fn operator() -> Result<(Operator, MeshOperator), String> {
    let origin = resolve_cloud_origin(None).map_err(|_| INVALID_CLOUD_ORIGIN)?;
    let state = ddg_agents_os::paths::state_dir().map_err(|_| "Local state unavailable")?;
    let run = ddg_agents_os::paths::run_dir().map_err(|_| "Local runtime unavailable")?;
    let cloud = Operator::new(
        Client::new(origin).map_err(|e| e.to_string())?,
        Store::platform(state.clone())
            .await
            .map_err(|e| e.to_string())?,
        OperatorKind::Native,
    );
    Ok((cloud.clone(), MeshOperator::new(cloud, run, state)))
}

pub(super) const INVALID_CLOUD_ORIGIN: &str =
    "Invalid DDG_CLOUD_URL. Set it to a valid Cloud origin or unset it to use DDG Cloud.";

struct Inventory {
    selection: Option<Selection>,
    rows: Vec<Machine>,
    urls: BTreeMap<String, String>,
    organizations: Vec<Organization>,
    switched: bool,
}

async fn mesh_inventory(op: &Operator, mesh: &MeshOperator) -> Result<Option<Inventory>, MeshError> {
    match load_inventory(op, mesh).await {
        Ok(inventory) => Ok(Some(inventory)),
        Err(MeshError::Cloud(CloudError::SignedOut)) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn load_inventory(op: &Operator, mesh: &MeshOperator) -> Result<Inventory, MeshError> {
    let organizations = op.organizations().await?;
    let mut inventory = Inventory {
        selection: None,
        rows: vec![],
        urls: BTreeMap::new(),
        organizations,
        switched: false,
    };
    let selection = match mesh.selection().await {
        Ok(selection) => selection,
        Err(MeshError::Ipc(ddg_agents_transport::mesh::Error::Stale)) => {
            inventory.switched = true;
            return Ok(inventory);
        }
        Err(e) => return Err(e),
    };
    let Some(selection) = selection else {
        return Ok(inventory);
    };
    inventory.rows = mesh.inventory(&selection).await?;
    if selection.node.as_ref().is_some_and(|n| n.confirmed.is_some()) {
        inventory.urls = mesh.sync_routes(&selection, &inventory.rows).await?;
    }
    inventory.selection = Some(selection);
    Ok(inventory)
}

fn key(row: &Machine) -> String {
    format!("cloud:{}", row.machine_id)
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn cloud_runtime_selector_does_not_replace_manual_cloud_alias() {
    let manual_profile = HostProfile {
        id: "cloud-fixture".into(),
        ..HostProfile::local_default()
    };
    let cloud_profile = HostProfile {
        id: "cloud:fixture".into(),
        expected_host_id: Some("pinned".into()),
        transport: HostTransport::CloudMesh {
            cloud_origin: "https://fixture.invalid".into(),
            organization_id: "org".into(),
            machine_id: "fixture".into(),
            headscale_node_id: "42".into(),
            node_public_key: "fixture".into(),
            mesh_ip: "100.64.0.1".parse().unwrap(),
        },
        ..manual_profile.clone()
    };
    assert!(manual(&manual_profile));
    assert!(!manual(&cloud_profile));
    assert_ne!(manual_profile.id, cloud_profile.id);
    assert!(manual_profile.validate().is_ok());
    assert!(cloud_profile.validate().is_ok());
    let mut refreshed = cloud_profile.clone();
    refreshed.label = "New label".into();
    assert!(same_pin(&cloud_profile, &refreshed));
    refreshed.expected_host_id = Some("replacement".into());
    assert!(!same_pin(&cloud_profile, &refreshed));
}
#[cfg(all(test, unix))]
mod lifecycle_tests {
    use super::*;
    use ::core::prelude::v1::test;
    use ddg_agents_cloud::origin::Origin;

    #[gpui::test]
    fn signed_out_refresh_is_quiet_and_disarms_polling(cx: &mut gpui::TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let inventory = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let raw = format!("http://{}", listener.local_addr().unwrap());
            let op = Operator::new(
                Client::new(resolve_cloud_origin(Some(&raw)).unwrap()).unwrap(),
                Store::fixture(root.join("secrets")),
                OperatorKind::Native,
            );
            let mesh = MeshOperator::new(op.clone(), root.clone(), root);
            let inventory = mesh_inventory(&op, &mesh).await.unwrap();
            assert!(tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await.is_err());
            inventory
        });
        assert!(inventory.is_none());
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        cx.update(|_, cx| desktop.update(cx, |d, _| {
            assert!(!d.mesh_ui.polling);
            d.mesh_ui.polling = true;
            d.mesh_ui.banner = Some("stale error".into());
            let request = d.mesh_ui.begin();
            d.apply_mesh_signed_out(request);
            assert!(!d.mesh_ui.polling);
            assert!(!d.mesh_ui.busy);
            assert!(d.mesh_ui.banner.is_none());
            assert!(d.mesh_ui.rows.is_empty());
        }));
    }

    #[gpui::test]
    fn inventory_never_dials_and_only_current_inventory_mutates_the_bridge(
        cx: &mut gpui::TestAppContext,
    ) {
        use serde_json::json;
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("mesh-operator.sock");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _entered = rt.enter();
            ddg_agents_os::ipc::LocalListener::bind(&socket)
                .unwrap()
                .into_tokio()
                .unwrap()
        };
        let org = "00000000-0000-0000-0000-000000000001";
        let machine = "00000000-0000-0000-0000-000000000002";
        let rows = |label| {
            vec![serde_json::from_value(json!({"machineId":machine,"organizationId":org,
        "hostId":"fixture-host","displayName":label,"createdAt":"fixture","contactStatus":"recent",
        "mesh":{"eligible":true,"state":"active","meshNodeId":"00000000-0000-0000-0000-000000000003",
        "headscaleNodeId":"42","nodePublicKey":"fixture-key","meshIp":"100.64.0.1","routes":[],"observations":[]}})).unwrap()]
        };
        let origin = "https://fixture.invalid";
        let selection = Selection {
            scope: ddg_agents_transport::mesh::Scope {
                daemon_boot_id: "fixture-boot".into(),
                epoch: 1,
                cloud_origin: origin.into(),
                account_id: "fixture-account".into(),
                organization_id: org.into(),
                operator_session_id: "fixture-session".into(),
            },
            org_kind: "personal".into(),
            organization_name: "Personal".into(),
            node: None,
        };
        // This reducer only projects profile data. It never reads credentials or contacts this origin.
        let mesh = MeshOperator::new(
            Operator::new(
                Client::new(Origin::parse(origin).unwrap()).unwrap(),
                Store::fixture(scratch.path().into()),
                OperatorKind::Native,
            ),
            scratch.path().into(),
            scratch.path().into(),
        );
        let id = format!("cloud:{machine}");
        let manual_id = format!("cloud-{machine}");
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        cx.update(|_, cx| {
            desktop.update(cx, |d, _| {
                d.machines.push(MachineView::new(HostProfile {
                    id: manual_id.clone(),
                    ..HostProfile::local_default()
                }));
                let first = d.mesh_ui.begin();
                d.apply_mesh_inventory(
                    first,
                    Some(selection.clone()),
                    rows("Original"),
                    Default::default(),
                    vec![],
                    false,
                    &mesh,
                );
                assert_eq!(d.bridge.generation(&id), None);
                assert_eq!(d.mesh_ui.rows.len(), 1);
            })
        });
        assert!(
            rt.block_on(async {
                tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept()).await
            })
            .is_err()
        );
        cx.update(|_, cx| {
            desktop.update(cx, |d, _| {
                let (mut profile, dial) = mesh.dial(&selection, &rows("Original")[0]).unwrap();
                profile.id = id.clone();
                assert_eq!(dial.socket, socket);
                assert!(d.apply_mesh_connect(profile, dial, &selection, Default::default()));
            })
        });
        let mut connection = rt.block_on(async {
            let (conn, _) =
                tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let mut conn = tokio::io::BufReader::new(conn);
            let request: serde_json::Value = ddg_agents_transport::mesh::event(&mut conn)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request["method"], "dial_host");
            conn
        });
        cx.update(|_, cx| {
            desktop.update(cx, |d, _| {
                let generation = d.bridge.generation(&id).unwrap();
                let late = d.mesh_ui.begin();
                let latest = d.mesh_ui.begin();
                d.apply_mesh_inventory(
                    latest,
                    Some(selection.clone()),
                    rows("Newest"),
                    Default::default(),
                    vec![],
                    false,
                    &mesh,
                );
                d.apply_mesh_inventory(
                    late,
                    Some(selection.clone()),
                    vec![],
                    Default::default(),
                    vec![],
                    false,
                    &mesh,
                );
                assert_eq!(d.machine(&id).unwrap().profile.label, "Newest");
                assert_eq!(d.bridge.generation(&id), Some(generation));
                let switched = d.mesh_ui.begin();
                d.apply_mesh_inventory(
                    switched,
                    None,
                    vec![],
                    Default::default(),
                    vec![],
                    true,
                    &mesh,
                );
                d.apply_mesh_inventory(
                    latest,
                    Some(selection.clone()),
                    rows("Old epoch"),
                    Default::default(),
                    vec![],
                    false,
                    &mesh,
                );
                assert!(d.mesh_ui.rows.is_empty());
                assert!(
                    d.mesh_ui
                        .banner
                        .as_deref()
                        .unwrap()
                        .contains("switched externally")
                );
                assert!(d.machine(&manual_id).is_some());
                assert_eq!(d.bridge.generation(&id), None);
            })
        });
        rt.block_on(async {
            use tokio::io::AsyncReadExt;
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(3), connection.read(&mut [0]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        });
    }
}

fn same_context(a: &Selection, b: &Selection) -> bool {
    a.scope.daemon_boot_id == b.scope.daemon_boot_id
        && a.scope.epoch == b.scope.epoch
        && a.scope.operator_session_id == b.scope.operator_session_id
}

fn same_pin(a: &HostProfile, b: &HostProfile) -> bool {
    a.transport == b.transport && a.expected_host_id == b.expected_host_id
}

fn source(profile: &HostProfile) -> ProfileSource {
    if matches!(profile.transport, HostTransport::CloudMesh { .. }) {
        ProfileSource::Cloud
    } else {
        ProfileSource::Manual
    }
}
pub(super) fn manual(profile: &HostProfile) -> bool {
    source(profile) == ProfileSource::Manual
}

impl Desktop {
    pub(super) fn watch_mesh(&self, cx: &mut Context<Self>) {
        let rt = self.bridge.cloud_runtime();
        cx.spawn(async move |desktop, cx| {
            loop {
                if rt
                    .spawn(async { tokio::time::sleep(std::time::Duration::from_secs(2)).await })
                    .await
                    .is_err()
                {
                    break;
                }
                if desktop
                    .update(cx, |d, cx| {
                        if d.mesh_ui.polling {
                            d.mesh_refresh(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn mesh_refresh(&mut self, cx: &mut Context<Self>) {
        if self.mesh_ui.busy {
            return;
        }
        let request = self.mesh_ui.begin();
        let rt = self.bridge.cloud_runtime();
        let task = rt.spawn(async {
            let (op, mesh) = operator().await.map_err(|e| (e, true))?;
            let inventory = mesh_inventory(&op, &mesh).await.map_err(|e| {
                // A locked/denied keyring must not be retried on each tick.
                let pause = matches!(
                    e,
                    MeshError::Cloud(CloudError::Store(_) | CloudError::ReauthRequired)
                );
                (e.to_string(), pause)
            })?;
            Ok(inventory.map(|inventory| (mesh, inventory)))
        });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                match result {
                    Ok(Ok(Some((mesh, inventory)))) => {
                        let Inventory { selection, rows, urls, organizations, switched } = inventory;
                        d.apply_mesh_inventory(
                            request,
                            selection,
                            rows,
                            urls,
                            organizations,
                            switched,
                            &mesh,
                        );
                    }
                    Ok(Ok(None)) => d.apply_mesh_signed_out(request),
                    Ok(Err((e, pause))) if d.mesh_ui.request == request => {
                        d.mesh_ui.busy = false;
                        if pause {
                            d.mesh_drain();
                            d.mesh_ui.banner = Some(e);
                        } else if e == "mesh context changed" || e.contains("session_revoked") {
                            d.mesh_drain();
                            d.mesh_ui.banner = Some(
                                if e == "mesh context changed" {
                                    "Active mesh switched externally — click Reconnect"
                                } else {
                                    "Revoked in Cloud — remote streams closed (host PTY preserved)"
                                }
                                .into(),
                            );
                        } else {
                            d.mesh_ui.banner = Some(e);
                        }
                    }
                    Err(_) if d.mesh_ui.request == request => {
                        d.mesh_ui.busy = false;
                        d.mesh_ui.polling = false;
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_mesh_signed_out(&mut self, request: u64) {
        if self.mesh_ui.request == request {
            self.mesh_signed_out();
        }
    }

    pub(super) fn mesh_signed_out(&mut self) {
        self.mesh_drain();
        self.mesh_ui.banner = None;
    }

    fn apply_mesh_inventory(
        &mut self,
        request: u64,
        selection: Option<Selection>,
        rows: Vec<Machine>,
        urls: std::collections::BTreeMap<String, String>,
        organizations: Vec<Organization>,
        switched: bool,
        mesh: &MeshOperator,
    ) {
        if self.mesh_ui.request != request {
            return;
        }
        self.mesh_ui.busy = false;
        if switched {
            self.mesh_drain();
            self.mesh_ui.organizations = organizations;
            self.mesh_ui.banner = Some(
                "Active mesh switched externally — select an organization to reconnect".into(),
            );
            return;
        }
        if !self.mesh_ui.polling {
            self.mesh_ui.banner = None;
        }
        self.mesh_ui.polling = true;
        self.mesh_ui.organizations = organizations;
        let removed: Vec<_> = self
            .machines
            .iter()
            .filter(|m| !manual(&m.profile))
            .filter_map(|m| {
                let stable = selection
                    .as_ref()
                    .zip(self.mesh_ui.selection.as_ref())
                    .is_some_and(|(s, old)| {
                        same_context(s, old)
                            && rows.iter().any(|row| {
                                key(row) == m.profile.id
                                    && mesh
                                        .dial(s, row)
                                        .is_ok_and(|(p, _)| same_pin(&p, &m.profile))
                            })
                    });
                (!stable).then(|| m.profile.id.clone())
            })
            .collect();
        for id in removed {
            self.mesh_disconnect(&id);
            self.mesh_ui.banner =
                Some("Revoked in Cloud — remote streams closed (host PTY preserved)".into());
        }
        for row in &rows {
            if let Some(machine) = self.machine_mut(&key(row)) {
                machine.profile.label.clone_from(&row.display_name);
            }
        }
        let enabled: HashSet<_> = rows
            .iter()
            .flat_map(|m| m.mesh.iter().flat_map(|m| &m.routes))
            .filter(|r| r.route.enabled)
            .map(|r| r.route.exposure_id.to_string())
            .collect();
        self.mesh_ui.forwards.retain(|id, (_, task)| {
            if enabled.contains(id) {
                true
            } else {
                task.abort();
                false
            }
        });
        if selection.as_ref().is_some_and(|s| s.org_kind == "team") {
            self.mesh_ui.banner =
                Some("Mesh disabled for Team orgs in PoC — switch to Personal to connect".into());
        }
        self.mesh_ui.selection = selection;
        self.mesh_ui.rows = rows;
        self.mesh_ui.urls = urls;
    }

    fn mesh_disconnect(&mut self, id: &str) {
        self.bridge.remove_machine(id);
        self.machines.retain(|m| m.profile.id != id);
        if self.active_host_id == id {
            self.active_host_id.clone_from(&self.default_host_id);
            self.active_room_id = None;
        }
    }

    pub(super) fn mesh_drain(&mut self) {
        self.mesh_ui.request += 1;
        self.mesh_ui.busy = false;
        self.mesh_ui.polling = false;
        self.mesh_ui.organizations.clear();
        for (_, task) in self.mesh_ui.forwards.drain().map(|(_, v)| v) {
            task.abort();
        }
        if let Some(task) = self.mesh_ui.reporter.take() {
            task.abort();
        }
        let ids: Vec<_> = self
            .machines
            .iter()
            .filter(|m| !manual(&m.profile))
            .map(|m| m.profile.id.clone())
            .collect();
        for id in ids {
            self.mesh_disconnect(&id);
        }
        self.mesh_ui.selection = None;
        self.mesh_ui.rows.clear();
        self.mesh_ui.urls.clear();
    }

    fn mesh_connect(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mesh_ui.busy {
            return;
        }
        let Some(selection) = self.mesh_ui.selection.clone() else {
            return;
        };
        let request = self.mesh_ui.begin();
        let rt = self.bridge.cloud_runtime();
        let task = rt.spawn(async move {
            let (_, mesh) = operator().await?;
            let rows = mesh
                .inventory(&selection)
                .await
                .map_err(|e| e.to_string())?;
            let row = rows
                .iter()
                .find(|row| key(row) == id)
                .ok_or("Cloud machine not found")?;
            let selection = mesh
                .activate(selection, "DDG Native")
                .await
                .map_err(|e| e.to_string())?;
            let (mut profile, dial) = mesh.dial(&selection, row).map_err(|e| e.to_string())?;
            profile.id = id;
            let urls = mesh
                .sync_routes(&selection, &rows)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((profile, dial, selection, urls, mesh))
        });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                if d.mesh_ui.request != request {
                    return;
                }
                d.mesh_ui.busy = false;
                match result {
                    Ok(Ok((profile, dial, selection, urls, mesh))) => {
                        if !d.apply_mesh_connect(profile, dial, &selection, urls) {
                            return;
                        }
                        if let Some(old) = d.mesh_ui.reporter.take() {
                            old.abort();
                        }
                        d.mesh_ui.reporter = Some(
                            rt.spawn(async move {
                                let _ = mesh.report_events(&selection).await;
                            })
                            .abort_handle(),
                        );
                    }
                    Ok(Err(e)) => d.mesh_ui.banner = Some(e),
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_mesh_connect(
        &mut self,
        profile: HostProfile,
        dial: ddg_agents_transport::mesh::OperatorDial,
        selection: &Selection,
        urls: std::collections::BTreeMap<String, String>,
    ) -> bool {
        if !self
            .mesh_ui
            .selection
            .as_ref()
            .is_some_and(|current| same_context(current, selection))
        {
            return false;
        }
        self.mesh_disconnect(&profile.id);
        self.bridge
            .add_machine_with_scope(profile.clone(), Some(dial));
        self.machines.push(MachineView::new(profile));
        self.mesh_ui.selection = Some(selection.clone());
        self.mesh_ui.urls = urls;
        self.mesh_ui.banner = None;
        true
    }

    fn mesh_select_org(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mesh_ui.busy {
            return;
        }
        self.mesh_ui.busy = true;
        let task = self.bridge.cloud_runtime().spawn(async move {
            let (op, mesh) = operator().await?;
            let list = op.organizations().await.map_err(|e| e.to_string())?;
            let org = list
                .iter()
                .find(|o| o.id.to_string() == id)
                .ok_or("Organization is no longer available")?;
            mesh.switch(org).await.map_err(|e| e.to_string())
        });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                d.mesh_ui.busy = false;
                match result {
                    Ok(Ok(_)) => {
                        d.mesh_drain();
                        d.mesh_ui.banner = None;
                        d.mesh_refresh(cx);
                    }
                    Ok(Err(e)) => d.mesh_ui.banner = Some(e),
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn mesh_local_action(
        &mut self,
        method: &'static str,
        mut params: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        if matches!(method, "mesh.enable" | "mesh.disable") {
            let Ok(origin) = resolve_cloud_origin(None) else {
                self.mesh_ui.banner = Some(INVALID_CLOUD_ORIGIN.into());
                cx.notify();
                return;
            };
            params["cloudOrigin"] = origin.as_str().into();
        }
        let task = self.bridge.cloud_runtime().spawn(async move {
            if method != "mesh.status" {
                HostBridge::cloud_admin_local(method, params).await?;
            }
            let status =
                HostBridge::cloud_admin_local("mesh.status", serde_json::json!({})).await?;
            let routes =
                HostBridge::cloud_admin_local("mesh.routes_list", serde_json::json!({})).await?;
            let routes: ddg_agents_cloud::mesh::RouteSnapshot =
                serde_json::from_value(routes).map_err(|_| "Invalid route response")?;
            Ok::<_, String>((status, routes.routes))
        });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                match result {
                    Ok(Ok((status, routes))) => {
                        d.mesh_ui.local = Some(status);
                        d.mesh_ui.local_routes = routes;
                    }
                    Ok(Err(error)) => d.mesh_ui.banner = Some(error),
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn mesh_input_is_current(&self, id: EntityId) -> bool {
        self.settings_modal()
            .is_some_and(|s| s.tab == SettingsTab::Machines)
            && self
                .mesh_ui
                .route_edit
                .as_ref()
                .is_some_and(|(input, _)| input.entity_id() == id)
    }

    fn mesh_forward(&mut self, id: String, slug: String, exposure: String, cx: &mut Context<Self>) {
        if let Some((_, task)) = self.mesh_ui.forwards.remove(&exposure) {
            task.abort();
            cx.notify();
            return;
        }
        let Some(selection) = self.mesh_ui.selection.clone() else {
            return;
        };
        let exposure_id = exposure.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = self.bridge.cloud_runtime().spawn(async move {
            let result: Result<(), String> = async {
                let (_, mesh) = operator().await?;
                let rows = mesh
                    .inventory(&selection)
                    .await
                    .map_err(|e| e.to_string())?;
                let row = rows
                    .iter()
                    .find(|r| {
                        key(r) == id
                            && r.mesh.iter().flat_map(|m| &m.routes).any(|r| {
                                r.route.enabled
                                    && r.route.exposure_id.to_string() == exposure
                                    && r.route.route_slug == slug
                            })
                    })
                    .ok_or("Preview is no longer exposed")?;
                let selection = mesh
                    .activate(selection, "DDG Native")
                    .await
                    .map_err(|e| e.to_string())?;
                let (reply, mut stream) = mesh
                    .forward(&selection, row, &slug, 0)
                    .await
                    .map_err(|e| e.to_string())?;
                let address = reply["address"]
                    .as_str()
                    .ok_or("Invalid forward response")?;
                let _ = tx.send(Ok(address.to_owned()));
                let mut byte = [0];
                tokio::io::AsyncReadExt::read(&mut stream, &mut byte)
                    .await
                    .map_err(|_| "Forward closed")?;
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let _ = tx.send(Err(error));
            }
        });
        let request = task.abort_handle();
        let task_id = request.id();
        self.mesh_ui
            .forwards
            .insert(exposure_id, ("Starting forward…".into(), request));
        cx.spawn(async move |desktop, cx| {
            while let Some(event) = rx.recv().await {
                let _ = desktop.update(cx, |d, cx| {
                    if let Some((status, _)) = d
                        .mesh_ui
                        .forwards
                        .values_mut()
                        .find(|(_, task)| task.id() == task_id)
                    {
                        match event {
                            Ok(address) => *status = address,
                            Err(e) => d.mesh_ui.banner = Some(e),
                        }
                        cx.notify();
                    }
                });
            }
            let _ = desktop.update(cx, |d, cx| {
                d.mesh_ui
                    .forwards
                    .retain(|_, (_, task)| task.id() != task_id);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn mesh_local_panel(&self, cx: &mut Context<Self>) -> Div {
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_1()
            .child("Cloud Mesh · Local route allowlist (127.0.0.1 only)")
            .child(Self::action_button(
                cx,
                "local-mesh-refresh",
                "Refresh local mesh",
                |d, _, cx| d.mesh_local_action("mesh.status", serde_json::json!({}), cx),
            ));
        if let Some(status) = &self.mesh_ui.local {
            let enabled = status["enabled"].as_bool().unwrap_or(false);
            panel = panel.child(Self::action_button(
                cx,
                "local-mesh-access",
                if enabled {
                    "Disable remote Cloud Mesh connections"
                } else {
                    "Allow remote Cloud Mesh connections"
                },
                move |d, _, cx| {
                    d.mesh_local_action(
                        if enabled { "mesh.disable" } else { "mesh.enable" },
                        serde_json::json!({}),
                        cx,
                    );
                },
            ));
        }
        if let Some((input, focus)) = &self.mesh_ui.route_edit {
            let draft = input.read(cx).value().to_owned();
            let entity = input.clone();
            let handle = focus.clone();
            let click = focus.clone();
            panel = panel
                .child("Route slug, loopback port, protocol (http or tcp)")
                .child(
                    div()
                        .id("mesh-route-input")
                        .track_focus(focus)
                        .relative()
                        .border_1()
                        .p_1()
                        .child(draft.clone())
                        .on_click(move |_, window, _| window.focus(&click))
                        .child(
                            canvas(
                                |_, _, _| (),
                                move |bounds, _, window, cx| {
                                    if handle.is_focused(window) {
                                        window.handle_input(
                                            &handle,
                                            ElementInputHandler::new(bounds, entity),
                                            cx,
                                        );
                                    }
                                },
                            )
                            .absolute()
                            .size_full()
                            .top_0()
                            .left_0(),
                        ),
                )
                .child(Self::action_button(
                    cx,
                    "mesh-route-save",
                    "Expose loopback port",
                    move |d, _, cx| {
                        let parts: Vec<_> = draft.split_whitespace().collect();
                        if let [slug, port, protocol] = parts.as_slice()
                            && let Ok(port) = port.parse::<u16>()
                        {
                            d.mesh_local_action(
                                "mesh.expose",
                                serde_json::json!({"slug":slug,"port":port,"protocol":protocol}),
                                cx,
                            );
                        } else {
                            d.mesh_ui.banner = Some(
                                "Enter a slug, port, and http or tcp (example: web 5173 http)"
                                    .into(),
                            );
                            cx.notify();
                        }
                    },
                ))
                .child(Self::action_button(
                    cx,
                    "mesh-route-cancel",
                    "Cancel",
                    |d, _, cx| {
                        d.mesh_ui.route_edit = None;
                        cx.notify();
                    },
                ));
        } else {
            panel = panel.child(Self::action_button(
                cx,
                "mesh-route-add",
                "Expose a local port",
                |d, _, cx| {
                    let desktop = cx.entity().downgrade();
                    d.mesh_ui.route_edit = Some((
                        cx.new(|_| ModalTextInput::new(desktop, "")),
                        cx.focus_handle(),
                    ));
                    cx.notify();
                },
            ));
        }
        for route in &self.mesh_ui.local_routes {
            let slug = route.route_slug.clone();
            let remove = slug.clone();
            let enabled = route.enabled;
            panel = panel.child(
                div()
                    .flex()
                    .gap_1()
                    .child(format!(
                        "{} · 127.0.0.1:{} · {:?}",
                        slug, route.target_port, route.protocol
                    ))
                    .child(Self::action_button(
                        cx,
                        stable_elem_id("mesh-route-toggle", &[&slug]),
                        if enabled { "Disable" } else { "Enable" },
                        move |d, _, cx| {
                            d.mesh_local_action(
                                "mesh.route_enabled",
                                serde_json::json!({"slug":slug,"enabled":!enabled}),
                                cx,
                            )
                        },
                    ))
                    .child(Self::action_button(
                        cx,
                        stable_elem_id("mesh-route-remove", &[&remove]),
                        "Remove",
                        move |d, _, cx| {
                            d.mesh_local_action(
                                "mesh.unexpose",
                                serde_json::json!({"slug":remove}),
                                cx,
                            )
                        },
                    )),
            );
        }
        panel.child("TCP forwarding opens a loopback port without HTTP Origin or CSRF protection.")
    }

    pub(super) fn mesh_discovery(&self, cx: &mut Context<Self>) -> Div {
        // Keep the local room list unchanged until there is Cloud content.
        // Settings → Machines is the sign-in and refresh entry point when idle.
        if self.mesh_ui.organizations.is_empty() && self.mesh_ui.banner.is_none() {
            return div();
        }
        let mut ui = div()
            .flex()
            .flex_col()
            .gap_1()
            .child("Cloud machines")
            .child(Self::action_button(
                cx,
                "mesh-refresh",
                "Refresh",
                |d, _, cx| d.mesh_refresh(cx),
            ));
        if let Some(selected) = &self.mesh_ui.selection {
            ui = ui.child(format!(
                "Organization: {}",
                sanitize_display_text(&selected.organization_name, DISPLAY_TEXT_LIMIT)
            ));
        }
        for org in &self.mesh_ui.organizations {
            let id = org.id.to_string();
            if self
                .mesh_ui
                .selection
                .as_ref()
                .is_some_and(|s| s.scope.organization_id == id)
            {
                continue;
            }
            ui = ui.child(Self::action_button(
                cx,
                stable_elem_id("mesh-org", &[&id]),
                format!(
                    "Switch to {}",
                    sanitize_display_text(&org.display_name, DISPLAY_TEXT_LIMIT)
                ),
                move |d, _, cx| d.mesh_select_org(id.clone(), cx),
            ));
        }
        if let Some(text) = &self.mesh_ui.banner {
            ui = ui.child(text.clone());
        }
        for row in &self.mesh_ui.rows {
            let id = key(row);
            let is_connected = self.machine(&id).is_some();
            let click_id = id.clone();
            let mut item =
                div().child(sanitize_display_text(&row.display_name, DISPLAY_TEXT_LIMIT));
            if row
                .mesh
                .as_ref()
                .is_some_and(|m| m.eligible && m.state == "active")
            {
                item = item.child(Self::action_button(
                    cx,
                    stable_elem_id("mesh-connect", &[&id]),
                    if is_connected {
                        "Disconnect"
                    } else {
                        "Connect"
                    },
                    move |d, _, cx| {
                        if is_connected {
                            d.mesh_disconnect(&click_id);
                            cx.notify();
                        } else {
                            d.mesh_connect(click_id.clone(), cx);
                        }
                    },
                ));
            } else {
                item = item.child("Not joined to mesh");
            }
            for route in row
                .mesh
                .iter()
                .flat_map(|m| &m.routes)
                .filter(|r| r.route.enabled)
            {
                let rid = route.route.exposure_id.to_string();
                if is_connected {
                    let (machine, slug, exposure) =
                        (id.clone(), route.route.route_slug.clone(), rid.clone());
                    let text = self
                        .mesh_ui
                        .forwards
                        .get(&rid)
                        .map(|(addr, _)| format!("Stop forward: {addr}"))
                        .unwrap_or_else(|| {
                            format!("Forward {} (no HTTP Origin/CSRF protection)", slug)
                        });
                    item = item.child(Self::action_button(
                        cx,
                        stable_elem_id("mesh-forward", &[&rid]),
                        text,
                        move |d, _, cx| {
                            d.mesh_forward(machine.clone(), slug.clone(), exposure.clone(), cx)
                        },
                    ));
                }
                if let Some(url) = self.mesh_ui.urls.get(&route.route.exposure_id.to_string()) {
                    let (open, copy) = (url.clone(), url.clone());
                    let rid = route.route.exposure_id.to_string();
                    item = item.child(
                        div()
                            .child(route.route.route_slug.clone())
                            .child(Self::action_button(
                                cx,
                                stable_elem_id("mesh-open", &[&rid]),
                                "Open preview",
                                move |_, _, cx| cx.open_url(&open),
                            ))
                            .child(Self::action_button(
                                cx,
                                stable_elem_id("mesh-copy", &[&rid]),
                                "Copy URL",
                                move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                                },
                            )),
                    );
                }
            }
            ui = ui.child(item);
        }
        ui
    }
}
