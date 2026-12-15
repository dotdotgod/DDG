use super::*;
use ddg_agents_cloud::{
    Error as CloudError,
    auth::{Operator, Organization},
    client::Client,
    enrollment::Machine,
    origin::{OperatorKind, resolve_cloud_origin},
    store::Store,
};
use ddg_agents_transport::{
    mesh::{Error as IpcError, OperatorDial},
    mesh_operator::{Error as MeshError, MeshOperator, Selection},
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProfileSource {
    Manual,
    Cloud,
}

#[derive(Default)]
pub(super) struct MeshUi {
    rows: Arc<Vec<Machine>>,
    has_personal: bool,
    wanted: HashMap<String, Option<HostProfile>>,
    refresh_done: Option<tokio::sync::watch::Receiver<()>>,
    retry: Duration,
    next_poll: Option<Instant>,
    stopped: bool,
    notice: Option<&'static str>,
    route_edit: Option<(Entity<ModalTextInput>, FocusHandle)>,
    forwards: HashMap<String, (String, tokio::task::AbortHandle)>,
    selection: Option<Selection>,
    local_notice: Option<&'static str>,
    forward_notice: Option<&'static str>,
    local: Option<serde_json::Value>,
    local_routes: Vec<ddg_agents_cloud::mesh::Route>,
    busy: bool,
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

    fn finish(&mut self, request: u64) -> bool {
        self.busy = false;
        !self.stopped && self.request == request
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

struct MeshRoutes {
    selection: Selection,
    dials: HashMap<String, (HostProfile, OperatorDial)>,
    urls: BTreeMap<String, String>,
    activated: bool,
}

async fn mesh_inventory(op: &Operator) -> Result<Option<(Organization, Vec<Machine>)>, MeshError> {
    let organizations = match op.organizations().await {
        Ok(orgs) => orgs,
        Err(CloudError::SignedOut) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let Some(org) = organizations.into_iter().find(|org| org.kind == "personal") else {
        return Ok(None);
    };
    let rows = op.machines(org.id).await?;
    Ok(Some((org, rows)))
}

async fn mesh_routes(
    mesh: &MeshOperator,
    org: &Organization,
    rows: &[Machine],
    previous: Option<&Selection>,
    wanted: &HashMap<String, Option<HostProfile>>,
) -> Result<MeshRoutes, MeshError> {
    let mut selection = mesh.personal_selection(org).await?;
    if previous.is_some_and(|old| {
        old.scope.cloud_origin != selection.scope.cloud_origin
            || old.scope.account_id != selection.scope.account_id
            || old.scope.organization_id != selection.scope.organization_id
            || old.scope.operator_session_id != selection.scope.operator_session_id
            || (old.scope.daemon_boot_id == selection.scope.daemon_boot_id
                && !same_context(old, &selection))
    }) {
        return Err(IpcError::Stale.into());
    }
    let dials: HashMap<_, _> = rows
        .iter()
        .filter_map(|row| {
            let id = key(row);
            let pin = wanted.get(&id)?;
            let (mut profile, dial) = mesh.dial(&selection, row).ok()?;
            profile.id.clone_from(&id);
            if pin.as_ref().is_some_and(|old| !same_pin(old, &profile)) {
                return None;
            }
            Some((id, (profile, dial)))
        })
        .collect();
    let already_active = previous.is_some_and(|old| {
        same_context(old, &selection) && confirmed(old) && confirmed(&selection)
    });
    let activated = !dials.is_empty() && !already_active;
    if activated {
        selection = mesh.activate(selection, "DDG Native").await?;
    }
    let urls = if already_active || activated {
        mesh.sync_routes(&selection, rows).await?
    } else {
        BTreeMap::new()
    };
    Ok(MeshRoutes {
        selection,
        dials,
        urls,
        activated,
    })
}

fn confirmed(selection: &Selection) -> bool {
    selection
        .node
        .as_ref()
        .is_some_and(|node| node.confirmed.is_some())
}

fn transient(error: &MeshError) -> bool {
    matches!(
        error,
        MeshError::Ipc(IpcError::Unavailable)
            | MeshError::Cloud(
                CloudError::Transport
                    | CloudError::Api {
                        status: 429 | 500..=599,
                        ..
                    }
            )
            | MeshError::JoinPendingRetryAfterExpiry { .. }
    )
}

fn route_denied(state: &ConnectionState) -> bool {
    match state {
        ConnectionState::AuthRequired(_) | ConnectionState::ProtocolIncompatible { .. } => true,
        // The dialer also reports a stale boot as HostKeyMismatch. A validated fresh
        // boot can recover that case, but never an actual denial or pin mismatch.
        ConnectionState::HostKeyMismatch(reason) => reason != "mesh context changed",
        _ => false,
    }
}

fn next_retry(delay: Duration) -> Duration {
    (delay * 2).clamp(Duration::from_secs(1), Duration::from_secs(30))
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

    #[test]
    fn intent_change_invalidates_result_without_releasing_in_flight_slot() {
        let mut ui = MeshUi::default();
        let running = ui.begin();
        ui.request += 1;
        assert!(ui.busy);
        assert!(!ui.finish(running));
        assert!(!ui.busy);
        let resync = ui.begin();
        assert!(ui.finish(resync));
    }

    #[test]
    fn backoff_caps_and_never_retries_denial_or_stale() {
        let mut delay = Duration::ZERO;
        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            delay = next_retry(delay);
            assert_eq!(delay, Duration::from_secs(seconds));
        }
        assert!(transient(&MeshError::JoinPendingRetryAfterExpiry {
            seconds: 120
        }));
        for error in [
            IpcError::Denied.into(),
            IpcError::Stale.into(),
            CloudError::Denied.into(),
        ] {
            assert!(!transient(&error));
        }
    }

    #[gpui::test]
    fn signed_out_refresh_is_quiet_and_disarms_polling(cx: &mut gpui::TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let inventory = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let raw = format!("http://{}", listener.local_addr().unwrap());
            let op = Operator::new(
                Client::new(resolve_cloud_origin(Some(&raw)).unwrap()).unwrap(),
                Store::fixture(root.join("secrets")),
                OperatorKind::Native,
            );
            let inventory = mesh_inventory(&op).await.unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
            inventory
        });
        assert!(inventory.is_none());
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        cx.update(|_, cx| {
            desktop.update(cx, |d, _| {
                assert!(d.mesh_ui.next_poll.is_none());
                d.mesh_ui.next_poll = Some(Instant::now());
                d.mesh_ui.notice = Some("stale error");
                let request = d.mesh_ui.begin();
                d.mesh_signed_out();
                assert!(d.mesh_ui.busy);
                assert!(!d.mesh_ui.finish(request));
                assert!(d.mesh_ui.next_poll.is_none());
                assert!(d.mesh_ui.stopped);
                assert!(!d.mesh_ui.busy);
                assert!(d.mesh_ui.notice.is_none());
                assert!(d.mesh_ui.rows.is_empty());
            })
        });
    }

    #[gpui::test]
    fn inventory_is_passive_and_only_wanted_routes_recover(cx: &mut gpui::TestAppContext) {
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
        let mesh = || {
            MeshOperator::new(
                Operator::new(
                    Client::new(Origin::parse(origin).unwrap()).unwrap(),
                    Store::fixture(scratch.path().into()),
                    OperatorKind::Native,
                ),
                scratch.path().into(),
                scratch.path().into(),
            )
        };
        let id = format!("cloud:{machine}");
        let routes = |selection: &Selection, label| {
            let (mut profile, dial) = mesh().dial(selection, &rows(label)[0]).unwrap();
            profile.id.clone_from(&id);
            assert_eq!(dial.socket, socket);
            MeshRoutes {
                selection: selection.clone(),
                dials: [(id.clone(), (profile, dial))].into(),
                urls: BTreeMap::new(),
                activated: false,
            }
        };
        let manual_id = format!("cloud-{machine}");
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        cx.update(|_, cx| {
            desktop.update(cx, |d, _| {
                d.machines.push(MachineView::new(HostProfile {
                    id: manual_id.clone(),
                    ..HostProfile::local_default()
                }));
                d.mesh_ui.rows = Arc::new(rows("Original"));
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
                d.mesh_ui.wanted.insert(id.clone(), None);
                d.apply_mesh_routes(mesh(), routes(&selection, "Original"), rt.handle());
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
                d.apply_mesh_routes(mesh(), routes(&selection, "Newest"), rt.handle());
                assert_eq!(d.machine(&id).unwrap().profile.label, "Newest");
                assert_eq!(d.bridge.generation(&id), Some(generation));
                d.apply_mesh_failure(IpcError::Unavailable.into());
                assert_eq!(d.mesh_ui.retry, Duration::from_secs(1));
                assert_eq!(d.mesh_ui.rows.len(), 1);
                assert!(d.mesh_ui.wanted.contains_key(&id));

                let mut restarted = selection.clone();
                restarted.scope.daemon_boot_id = "new-boot".into();
                d.apply_mesh_routes(mesh(), routes(&restarted, "Recovered"), rt.handle());
                assert_eq!(d.machine(&id).unwrap().profile.label, "Recovered");
                assert_ne!(d.bridge.generation(&id), Some(generation));
                assert_eq!(d.mesh_ui.retry, Duration::ZERO);

                d.mesh_ui.wanted.remove(&id);
                d.mesh_detach(&id);
                // Even if a result contains the detached route, don't reattach it.
                d.apply_mesh_routes(mesh(), routes(&restarted, "Not wanted"), rt.handle());
                assert!(d.machine(&id).is_none());

                d.apply_mesh_failure(IpcError::Stale.into());
                assert_eq!(d.mesh_ui.rows.len(), 1);
                assert!(d.mesh_ui.stopped);
                assert!(d.mesh_ui.next_poll.is_none());
                assert!(d.mesh_ui.wanted.is_empty());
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
        cx.spawn(async move |desktop, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if desktop
                    .update(cx, |d, cx| {
                        if !d.mesh_ui.busy
                            && d.mesh_ui.next_poll.is_some_and(|at| Instant::now() >= at)
                        {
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

    pub(super) fn mesh_resume(&mut self, cx: &mut Context<Self>) {
        self.mesh_ui.stopped = false;
        self.mesh_ui.retry = Duration::ZERO;
        self.mesh_ui.request += 1;
        self.mesh_refresh(cx);
    }

    pub(super) fn mesh_prepare_logout(&mut self) -> Option<tokio::sync::watch::Receiver<()>> {
        self.mesh_signed_out();
        self.mesh_ui.refresh_done.clone()
    }

    pub(super) fn mesh_refresh(&mut self, cx: &mut Context<Self>) {
        if self.mesh_ui.busy || self.mesh_ui.stopped {
            return;
        }
        let wanted = self.mesh_ui.wanted.clone();
        let previous = self.mesh_ui.selection.clone();
        let request = self.mesh_ui.begin();
        let rt = self.bridge.cloud_runtime();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (done, wait) = tokio::sync::watch::channel(());
        self.mesh_ui.refresh_done = Some(wait);
        let task = rt.spawn(async move {
            // Logout must wait for durable selection/join publication before cleanup.
            let _completion = done;
            let (op, mesh) = operator().await.map_err(|_| MeshError::Storage)?;
            let Some((org, rows)) = mesh_inventory(&op).await? else {
                return Ok(None);
            };
            // Publish discovery before touching IPC, including while the local node joins.
            let rows = Arc::new(rows);
            let _ = tx.send(rows.clone());
            let routes = mesh_routes(&mesh, &org, &rows, previous.as_ref(), &wanted).await?;
            Ok::<_, MeshError>(Some((mesh, routes)))
        });
        cx.spawn(async move |desktop, cx| {
            if let Ok(rows) = rx.await {
                let _ = desktop.update(cx, |d, cx| {
                    if !d.mesh_ui.stopped && d.mesh_ui.request == request {
                        d.mesh_ui.has_personal = true;
                        d.mesh_ui.rows = rows;
                        cx.notify();
                    }
                });
            }
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                d.mesh_ui.refresh_done = None;
                let current = d.mesh_ui.finish(request);
                if d.mesh_ui.stopped {
                    return;
                }
                match result {
                    Ok(Ok(Some((mesh, routes)))) if current => {
                        d.apply_mesh_routes(mesh, routes, &rt)
                    }
                    Ok(Ok(Some(_))) => d.mesh_refresh(cx),
                    Ok(Ok(None)) | Ok(Err(MeshError::Cloud(CloudError::SignedOut))) => {
                        d.mesh_signed_out()
                    }
                    Ok(Err(error)) => d.apply_mesh_failure(error),
                    Err(_) => d.apply_mesh_failure(IpcError::Unavailable.into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn mesh_signed_out(&mut self) {
        self.mesh_stop();
        self.mesh_ui.has_personal = false;
        self.mesh_ui.rows = Arc::default();
        self.mesh_ui.notice = None;
        self.mesh_ui.forward_notice = None;
    }

    fn apply_mesh_failure(&mut self, error: MeshError) {
        self.mesh_ui.urls.clear();
        if transient(&error) {
            self.mesh_ui.retry = next_retry(self.mesh_ui.retry);
            self.mesh_ui.next_poll = Some(Instant::now() + self.mesh_ui.retry);
            self.mesh_ui.notice = Some("Cloud connection interrupted. Retrying…");
        } else {
            self.mesh_stop();
            self.mesh_ui.notice = Some(match error {
                MeshError::Ipc(IpcError::Stale) => {
                    "Cloud mesh changed outside DDG. Automatic connections paused."
                }
                MeshError::Cloud(_) | MeshError::Ipc(IpcError::Denied) => {
                    "Cloud access unavailable. Check your sign-in in Settings."
                }
                _ => "Cloud connection unavailable. Check Settings.",
            });
        }
    }

    fn apply_mesh_routes(
        &mut self,
        mesh: MeshOperator,
        routes: MeshRoutes,
        rt: &tokio::runtime::Handle,
    ) {
        let MeshRoutes {
            selection,
            mut dials,
            urls,
            activated,
        } = routes;
        let same = self
            .mesh_ui
            .selection
            .as_ref()
            .is_some_and(|old| same_context(old, &selection));
        let mut removed = Vec::new();
        for m in self.machines.iter_mut().filter(|m| !manual(&m.profile)) {
            let id = &m.profile.id;
            if !dials.contains_key(id) {
                removed.push(id.clone());
            } else if same || route_denied(&m.conn_state) {
                if let Some((profile, _)) = dials.remove(id) {
                    m.profile.label = profile.label;
                }
            } else {
                // The old bridge is scoped to the old boot; don't reuse it.
                removed.push(id.clone());
            }
        }
        for id in removed {
            self.mesh_detach(&id);
        }
        self.mesh_ui.wanted.retain(|id, _| {
            dials.contains_key(id) || self.machines.iter().any(|m| m.profile.id == *id)
        });
        for (id, (profile, dial)) in dials {
            if let Some(pin) = self.mesh_ui.wanted.get_mut(&id) {
                *pin = Some(profile.clone());
                self.bridge
                    .add_machine_with_scope(profile.clone(), Some(dial));
                self.machines.push(MachineView::new(profile));
            }
        }
        self.mesh_ui.forwards.retain(|id, (_, task)| {
            let enabled = same
                && self
                    .mesh_ui
                    .rows
                    .iter()
                    .filter(|m| self.mesh_ui.wanted.contains_key(&key(m)))
                    .flat_map(|m| m.mesh.iter().flat_map(|m| &m.routes))
                    .any(|r| r.route.enabled && r.route.exposure_id.to_string() == *id);
            if !enabled {
                task.abort();
            }
            enabled
        });
        if activated
            || (confirmed(&selection)
                && self
                    .mesh_ui
                    .reporter
                    .as_ref()
                    .is_some_and(|task| task.is_finished()))
        {
            if let Some(old) = self.mesh_ui.reporter.take() {
                old.abort();
            }
            let selection = selection.clone();
            self.mesh_ui.reporter = Some(
                rt.spawn(async move {
                    let _ = mesh.report_events(&selection).await;
                })
                .abort_handle(),
            );
        }
        self.mesh_ui.selection = Some(selection);
        self.mesh_ui.urls = urls;
        self.mesh_ui.retry = Duration::ZERO;
        self.mesh_ui.next_poll = Some(Instant::now() + Duration::from_secs(2));
        self.mesh_ui.notice = None;
    }

    fn mesh_detach(&mut self, id: &str) {
        self.bridge.remove_machine(id);
        self.agent_ui.invalidate();
        self.machines.retain(|m| m.profile.id != id);
        if self.active_host_id == id {
            self.active_host_id.clone_from(&self.default_host_id);
            self.active_room_id = None;
        }
    }

    fn mesh_stop(&mut self) {
        self.mesh_ui.request += 1;
        self.mesh_ui.stopped = true;
        self.mesh_ui.next_poll = None;
        self.mesh_ui.retry = Duration::ZERO;
        self.mesh_ui.wanted.clear();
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
            self.mesh_detach(&id);
        }
        self.mesh_ui.selection = None;
        self.mesh_ui.urls.clear();
    }

    fn mesh_toggle(&mut self, id: String, cx: &mut Context<Self>) {
        if self.mesh_ui.stopped {
            return;
        }
        // Let shared mutations finish, but reconcile against the new intent.
        self.mesh_ui.request += 1;
        if self.mesh_ui.wanted.remove(&id).is_some() {
            self.mesh_detach(&id);
            if let Some(row) = self.mesh_ui.rows.iter().find(|row| key(row) == id) {
                for route in row.mesh.iter().flat_map(|m| &m.routes) {
                    if let Some((_, task)) = self
                        .mesh_ui
                        .forwards
                        .remove(&route.route.exposure_id.to_string())
                    {
                        task.abort();
                    }
                }
            }
        } else {
            self.mesh_ui.wanted.insert(id, None);
        }
        self.mesh_refresh(cx);
    }

    pub(super) fn mesh_local_action(
        &mut self,
        method: &'static str,
        mut params: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        if matches!(method, "mesh.enable" | "mesh.disable") {
            let Ok(origin) = resolve_cloud_origin(None) else {
                self.mesh_ui.local_notice = Some(INVALID_CLOUD_ORIGIN);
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
                        d.mesh_ui.local_notice = None;
                    }
                    Ok(Err(_)) => {
                        d.mesh_ui.local_notice = Some("Could not update local mesh settings.")
                    }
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
        self.mesh_ui.forward_notice = None;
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
                            Err(_) => {
                                d.mesh_ui.forward_notice =
                                    Some("Could not start or keep the preview forward open.")
                            }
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
                        if enabled {
                            "mesh.disable"
                        } else {
                            "mesh.enable"
                        },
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
                            d.mesh_ui.local_notice = Some(
                                "Enter a slug, port, and http or tcp (example: web 5173 http).",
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
        panel
            .children(self.mesh_ui.local_notice)
            .child("TCP forwarding opens a loopback port without HTTP Origin or CSRF protection.")
    }

    pub(super) fn mesh_discovery(&self, cx: &mut Context<Self>) -> Div {
        if !self.mesh_ui.has_personal && self.mesh_ui.notice.is_none() {
            return div();
        }
        let mut ui = div().flex().flex_col().gap_0p5().flex_none().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px_1()
                .text_xs()
                .child("Cloud machines")
                .child(
                    div()
                        .text_color(rgb(0x9a9a9a))
                        .child(self.mesh_ui.rows.len().to_string()),
                ),
        );
        for notice in self
            .mesh_ui
            .notice
            .into_iter()
            .chain(self.mesh_ui.forward_notice)
        {
            ui = ui.child(
                div()
                    .px_1()
                    .text_xs()
                    .text_color(rgb(0xb6bbc1))
                    .child(notice),
            );
        }
        for row in self.mesh_ui.rows.iter() {
            let id = key(row);
            let machine = self.machine(&id);
            let is_connected =
                machine.is_some_and(|m| matches!(m.conn_state, ConnectionState::Connected { .. }));
            let wanted = self.mesh_ui.wanted.contains_key(&id);
            let eligible = row
                .mesh
                .as_ref()
                .is_some_and(|m| m.eligible && m.state == "active");
            let clickable = !self.mesh_ui.stopped && (eligible || wanted);
            let (status, color) = match machine.map(|m| &m.conn_state) {
                Some(ConnectionState::Connected { .. }) => {
                    ("Connected · click to disconnect", 0x82bd87)
                }
                Some(ConnectionState::Reconnecting { .. }) => {
                    ("Reconnecting · click to cancel", 0xe5c07b)
                }
                Some(ConnectionState::Connecting) | None if wanted => {
                    ("Connecting · click to cancel", 0xe5c07b)
                }
                Some(_) => ("Connection unavailable · click to disconnect", 0xf08080),
                None if self.mesh_ui.stopped => ("Cloud connection unavailable", 0xf08080),
                None if !eligible => ("Not joined to Cloud mesh", 0x888888),
                None => ("Not connected · click to connect", 0x9a9a9a),
            };
            let scale = self.scale.current;
            let row_button = Self::action_button_with_style(
                cx,
                stable_elem_id("mesh-connect", &[&id]),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(Icon::Server, scale.px(12.), rgb(0x9a9a9a)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(sanitize_display_text(&row.display_name, DISPLAY_TEXT_LIMIT)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .size(px(scale.px(7.)))
                            .rounded_full()
                            .border_1()
                            .border_color(rgb(color))
                            .when(is_connected || wanted || self.mesh_ui.stopped, |dot| {
                                dot.bg(rgb(color))
                            }),
                    ),
                clickable,
                |button| button.when(clickable, |button| button.hover(|s| s.bg(rgb(0x242424)))),
                {
                    let id = id.clone();
                    move |d, _, cx| d.mesh_toggle(id.clone(), cx)
                },
            )
            .tooltip(move |_, cx| {
                cx.new(|_| AgentTooltip(status.into(), scale.px(220.)))
                    .into()
            });
            let mut item = div().child(row_button);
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
