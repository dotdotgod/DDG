use super::*;
use ddg_agents_cloud::{
    Error as CloudError,
    auth::Operator,
    client::Client,
    enrollment::Machine,
    origin::{OperatorKind, Origin, resolve_cloud_origin},
    store::Store,
};
use ddg_agents_transport::{
    mesh::{NativeRelay, OperatorDial, ReconnectHint},
    mesh_operator::{Error as MeshError, MeshOperator, Selection},
    quic_service::ServiceTarget,
};

#[derive(Default)]
pub(super) struct MeshUi {
    rows: Arc<Vec<Machine>>,
    wanted: HashMap<String, Option<HostProfile>>,
    reconnect_hints: HashMap<String, (HostProfile, ReconnectHint)>,
    warm_relay: NativeRelay,
    refresh_done: Option<tokio::sync::watch::Receiver<()>>,
    retry: Duration,
    events: Option<Task<()>>,
    pending: bool,
    stopped: bool,
    notice: Option<&'static str>,
    selection: Option<Selection>,
    operator: Option<Operator>,
    local_notice: Option<&'static str>,
    local: Option<serde_json::Value>,
    busy: bool,
    request: u64,
}

impl MeshUi {
    pub(super) fn browser_target(
        &self,
        parent: &HostProfile,
        session_id: &str,
        generation: u64,
    ) -> Option<(String, String, ddg_agents_transport::mesh::Scope, ServiceTarget)> {
        let selection = self.selection.as_ref()?;
        let operator = self.operator.as_ref()?;
        if operator.client().origin() != &resolve_cloud_origin(None).ok()? {
            return None;
        }
        let row = self.rows.iter().find(|row| key(row) == parent.id)?;
        let mesh = MeshOperator::new(operator.clone());
        let (profile, _) = mesh.terminal_dial(selection, row).ok()?;
        if !same_pin(&profile, parent) {
            return None;
        }
        let target = mesh.service_target(selection, row, session_id, generation).ok()?;
        Some((row.display_name.clone(), row.machine_id.to_string(), selection.scope.clone(), target))
    }

    fn invalidate(&mut self) -> bool {
        self.pending = self.busy && !self.stopped;
        !self.busy && !self.stopped && self.retry.is_zero()
    }

    fn begin(&mut self) -> u64 {
        self.pending = false;
        self.request += 1;
        self.busy = true;
        self.request
    }

    fn finish(&mut self, request: u64) -> bool {
        self.busy = false;
        !self.stopped && self.request == request
    }
}

#[cfg(test)]
pub(super) fn service_browser_cloud_fixture(desktop: &mut Desktop, dir: PathBuf) {
    let origin = resolve_cloud_origin(None).unwrap();
    let org = "00000000-0000-0000-0000-000000000001";
    let operator = Operator::new(Client::new(origin.clone()).unwrap(), Store::fixture(dir), OperatorKind::Native);
    let selection = Selection {
        scope: ddg_agents_transport::mesh::Scope {
            cloud_origin: origin.as_str().into(), account_id: "fixture-account".into(), organization_id: org.into(),
            operator_session_id: "00000000-0000-0000-0000-000000000004".into(),
        },
        org_kind: "personal".into(),
    };
    let row = serde_json::from_value(serde_json::json!({"machineId":"00000000-0000-0000-0000-000000000002",
        "organizationId":org,"hostId":"fixture-host","displayName":"Fixture Machine","createdAt":"fixture","contactStatus":"recent"})).unwrap();
    let (profile, _) = MeshOperator::new(operator.clone()).terminal_dial(&selection, &row).unwrap();
    desktop.active_host_id.clone_from(&profile.id);
    desktop.machines[0].profile = profile;
    desktop.mesh_ui.operator = Some(operator);
    desktop.mesh_ui.selection = Some(selection);
    desktop.mesh_ui.rows = Arc::new(vec![row]);
}

async fn operator_at(origin: Origin) -> Result<Operator, String> {
    let state = ddg_agents_os::paths::state_dir().map_err(|_| "Local state unavailable")?;
    Ok(Operator::new(
        Client::new(origin).map_err(|e| e.to_string())?,
        Store::platform(state)
            .await
            .map_err(|e| e.to_string())?,
        OperatorKind::Native,
    ))
}

pub(super) const INVALID_CLOUD_ORIGIN: &str =
    "Invalid DDG_CLOUD_URL. Set it to a valid Cloud origin or unset it to use DDG Cloud.";

struct MeshRoutes {
    selection: Selection,
    dials: HashMap<String, (HostProfile, OperatorDial)>,
}

async fn mesh_inventory(
    op: &Operator,
    previous: Option<&Selection>,
) -> Result<Option<(Selection, Vec<Machine>)>, MeshError> {
    let identity = previous
        .map(|old| {
            let session = old.scope.operator_session_id.parse().map_err(|_| MeshError::Stale)?;
            let account = old.scope.account_id.parse().map_err(|_| MeshError::Stale)?;
            Ok::<_, MeshError>((session, account))
        })
        .transpose()?;
    let inventory = op.personal_mesh_inventory(identity).await.map_err(|error| match error {
        CloudError::ReauthRequired => MeshError::Stale,
        other => other.into(),
    })?;
    let Some((session, org, rows)) = inventory else {
        return Ok(None);
    };
    let selection = Selection {
        scope: ddg_agents_transport::mesh::Scope {
            cloud_origin: op.client().origin().as_str().into(),
            account_id: session.account.user_id.to_string(),
            organization_id: org.id.to_string(),
            operator_session_id: session.session_id.to_string(),
        },
        org_kind: org.kind,
    };
    if previous.is_some_and(|old| !same_context(old, &selection)) {
        return Err(MeshError::Stale);
    }
    Ok(Some((selection, rows)))
}

fn pinned_dial(
    mesh: &MeshOperator,
    selection: &Selection,
    row: &Machine,
    pin: Option<&HostProfile>,
) -> Option<(HostProfile, OperatorDial)> {
    let (profile, dial) = mesh.terminal_dial(selection, row).ok()?;
    if pin.is_some_and(|old| !same_pin(old, &profile)) {
        return None;
    }
    Some((profile, dial))
}

// Missing SSE may mean lost membership or a pre-SSE server. Recheck once per outage.
#[derive(Default)]
struct AccessChecks {
    missing: bool,
    auth: bool,
}

impl AccessChecks {
    fn needed(&mut self, result: Result<(), CloudError>) -> bool {
        let notified = match result {
            Err(CloudError::Api { status: 404, .. }) => &mut self.missing,
            Err(CloudError::SignedOut | CloudError::ReauthRequired) => &mut self.auth,
            _ => return false,
        };
        !std::mem::replace(notified, true)
    }
}

fn transient(error: &MeshError) -> bool {
    match error {
        MeshError::Unavailable => true,
        MeshError::Cloud(error) => error.is_retryable(),
        _ => false,
    }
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

pub(super) fn next_retry(delay: Duration) -> Duration {
    (delay * 2).clamp(Duration::from_secs(1), Duration::from_secs(30))
}

fn key(row: &Machine) -> String {
    format!("cloud:{}", row.machine_id)
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn cloud_runtime_selector_does_not_replace_local_cloud_alias() {
    let local_profile = HostProfile {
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
        },
        ..local_profile.clone()
    };
    assert_ne!(local_profile.id, cloud_profile.id);
    assert!(local_profile.validate().is_ok());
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

    #[test]
    fn mesh_invalidations_coalesce_during_fetch_and_respect_backoff() {
        let mut ui = MeshUi::default();
        assert!(ui.invalidate());
        let running = ui.begin();
        assert!(!ui.invalidate());
        assert!(!ui.invalidate());
        assert!(ui.finish(running));
        assert!(ui.pending);
        let follow_up = ui.begin();
        assert!(ui.finish(follow_up));
        assert!(!ui.pending);
        ui.retry = next_retry(Duration::ZERO);
        assert!(!ui.invalidate());
        ui.stopped = true;
        ui.retry = Duration::ZERO;
        assert!(!ui.invalidate());
    }

    #[test]
    fn auth_reset_invalidates_result_without_releasing_in_flight_slot() {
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
        assert!(transient(&CloudError::Transport.into()));
        assert!(transient(&CloudError::RetryLater.into()));
        for error in [
            MeshError::Stale,
            CloudError::Denied.into(),
            CloudError::SignedOut.into(),
            CloudError::ReauthRequired.into(),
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
            let inventory = mesh_inventory(&op, None).await.unwrap();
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
                assert!(d.mesh_ui.events.is_none());
                d.mesh_ui.retry = Duration::from_secs(1);
                d.mesh_ui.notice = Some("stale error");
                let request = d.mesh_ui.begin();
                d.mesh_signed_out();
                assert!(d.mesh_ui.busy);
                assert!(!d.mesh_ui.finish(request));
                assert!(d.mesh_ui.retry.is_zero());
                assert!(d.mesh_ui.stopped);
                assert!(!d.mesh_ui.busy);
                assert!(d.mesh_ui.notice.is_none());
                assert!(d.mesh_ui.rows.is_empty());
            })
        });
    }

    #[gpui::test]
    fn mesh_missing_stream_rechecks_once_and_rest_denial_clears_intent(cx: &mut gpui::TestAppContext) {
        let missing = || CloudError::Api { status: 404, code: ddg_agents_cloud::ApiCode::Unknown };
        let mut checks = AccessChecks::default();
        let scratch = tempfile::tempdir().unwrap();
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        cx.update(|_, cx| {
            desktop.update(cx, |d, _| {
                service_browser_cloud_fixture(d, scratch.path().into());
                let id = key(&d.mesh_ui.rows[0]);
                d.mesh_ui.wanted.insert(id.clone(), None);
                assert!(checks.needed(Err(missing())));
                assert!(d.mesh_ui.invalidate());
                assert!(!checks.needed(Err(missing())));
                assert_eq!(d.mesh_ui.rows.len(), 1);
                assert!(d.mesh_ui.wanted.contains_key(&id));
                assert!(!d.mesh_ui.stopped);
                d.apply_mesh_failure(missing().into());
                assert!(d.mesh_ui.stopped);
                assert!(d.mesh_ui.rows.is_empty());
                assert!(d.mesh_ui.wanted.is_empty());
                assert!(d.mesh_ui.selection.is_none());
                assert!(d.mesh_ui.operator.is_none());
            });
        });
    }

    #[gpui::test]
    fn rooms_sidebar_orders_machines_and_hides_only_exact_local_identity(cx: &mut gpui::TestAppContext) {
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        let row = |n: u32, host_id: &str| -> Machine {
            serde_json::from_value(serde_json::json!({
                "machineId": format!("00000000-0000-0000-0000-{n:012}"),
                "organizationId": "00000000-0000-0000-0000-000000000099",
                "hostId": host_id, "displayName": "Fixture", "createdAt": "fixture", "contactStatus": "recent"
            })).unwrap()
        };
        let rows = vec![row(4, "shared"), row(1, "daemon-local"), row(3, "local"), row(2, "Daemon-Local")];
        let selectors: Vec<&'static str> = rows.iter().map(|row| &*format!("machine-row:{}", key(row)).leak()).collect();
        let self_id = key(&rows[1]);
        cx.update(|_, app| desktop.update(app, |d, cx| {
            d.mesh_ui.rows = Arc::new(rows);
            d.mesh_ui.wanted.insert(self_id.clone(), None);
            let mut inbox = HostBridge::new(&[]).take_inbox();
            for state in [
                ConnectionState::Connected { host_id: "daemon-local".into(), conn_id: 2, features: vec![] },
                ConnectionState::Reconnecting { attempt: 1, reason: "fixture".into() },
            ] {
                d.handle_host_event("local", None, BridgeEvent::StateChanged(state), &mut inbox, cx);
            }
            assert_eq!(d.mesh_ui.rows.len(), 4);
            assert!(!d.mesh_ui.wanted.contains_key(&self_id));
            cx.notify();
        }));
        cx.run_until_parked();
        assert!(cx.debug_bounds(selectors[1]).is_none());
        let ordered = ["machine-row:local", selectors[0], selectors[2], selectors[3]];
        let y = ordered.map(|id| cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}")).top());
        assert!(y.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[gpui::test]
    fn connection_hints_follow_sidebar_state(cx: &mut gpui::TestAppContext) {
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        let row = serde_json::from_value::<Machine>(serde_json::json!({
            "machineId": "00000000-0000-0000-0000-000000000002",
            "organizationId": "00000000-0000-0000-0000-000000000001",
            "hostId": "fixture-host", "displayName": "Fixture", "createdAt": "fixture", "contactStatus": "recent"
        })).unwrap();
        let id = key(&row);
        cx.update(|_, app| desktop.update(app, |d, _| {
            d.mesh_ui.rows = Arc::new(vec![row]);
            d.mesh_ui.wanted.insert(id.clone(), None);
            let status = |d: &Desktop| d.mesh_sidebar_rows().next().unwrap().3;
            let connecting = "Connecting…";
            assert_eq!(status(d), (false, 0xe5c07b, connecting));
            d.machines.push(MachineView::new(HostProfile {
                id: id.clone(),
                ..HostProfile::local_default()
            }));
            for (state, expected) in [
                (ConnectionState::Connecting, connecting),
                (ConnectionState::AuthRequired("private error".into()), "Authentication required. Check DDG Cloud sign-in in Settings."),
                (ConnectionState::Disconnected("private error".into()), "Offline. Click to reconnect."),
                (ConnectionState::Reconnecting { attempt: 2, reason: "private error".into() }, "Retrying automatically."),
            ] {
                d.machine_mut(&id).unwrap().conn_state = state;
                let (clickable, _, hint) = status(d);
                assert!(clickable);
                assert_eq!(hint, expected);
            }
        }));
    }

    #[gpui::test]
    fn inventory_is_passive_and_only_wanted_routes_recover(cx: &mut gpui::TestAppContext) {
        use serde_json::json;
        let scratch = tempfile::tempdir().unwrap();
        let org = "00000000-0000-0000-0000-000000000001";
        let machine = "00000000-0000-0000-0000-000000000002";
        let rows = |label| {
            vec![serde_json::from_value(json!({"machineId":machine,"organizationId":org,
        "hostId":"fixture-host","displayName":label,"createdAt":"fixture","contactStatus":"recent"})).unwrap()]
        };
        let origin = resolve_cloud_origin(None).unwrap();
        let selection = Selection {
            scope: ddg_agents_transport::mesh::Scope {
                cloud_origin: origin.as_str().into(),
                account_id: "fixture-account".into(),
                organization_id: org.into(),
                operator_session_id: "00000000-0000-0000-0000-000000000004".into(),
            },
            org_kind: "personal".into(),
        };
        // The empty fixture store rejects grants locally, without sending Cloud requests.
        let op = Operator::new(
            Client::new(origin).unwrap(),
            Store::fixture(scratch.path().into()),
            OperatorKind::Native,
        );
        let mesh = || MeshOperator::new(op.clone());
        let id = format!("cloud:{machine}");
        let routes = |selection: &Selection, label| {
            let (mut profile, dial) = mesh().terminal_dial(selection, &rows(label)[0]).unwrap();
            profile.id.clone_from(&id);
            MeshRoutes {
                selection: selection.clone(),
                dials: [(id.clone(), (profile, dial))].into(),
            }
        };
        let manual_id = format!("cloud-{machine}");
        let (desktop, cx) = crate::tests::headless::desktop(cx);
        cx.simulate_resize(size(px(900.), px(650.)));
        cx.update(|_, cx| {
            desktop.update(cx, |d, cx| {
                d.machines.push(MachineView::new(HostProfile {
                    id: manual_id.clone(),
                    ..HostProfile::local_default()
                }));
                d.apply_mesh_inventory(op.clone(), selection.clone(), rows("Original"));
                assert_eq!(d.bridge.generation(&id), None);
                assert_eq!(d.mesh_ui.rows.len(), 1);
                // The next inventory poll is still in flight when the user clicks.
                d.mesh_ui.begin();
                cx.notify();
            })
        });
        let click = |cx: &mut VisualTestContext, selector: &'static str| {
            cx.run_until_parked();
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
            cx.simulate_click(bounds.center(), Modifiers::none());
        };
        let row: &str = format!("machine-row:{id}").leak();
        click(cx, row);
        cx.update(|_, cx| {
            desktop.update(cx, |d, cx| {
                assert!(d.mesh_ui.busy);
                assert!(d.mesh_ui.wanted.get(&id).unwrap().is_some());
                let generation = d.bridge.generation(&id).unwrap();
                d.apply_mesh_inventory(op.clone(), selection.clone(), rows("Polled"));
                assert_eq!(d.bridge.generation(&id), Some(generation));
                assert_eq!(d.machine(&id).unwrap().profile.label, "Polled");
                assert!(!d.machine(&id).unwrap().collapsed);
                cx.notify();
            })
        });
        for state in [
            ConnectionState::Connecting,
            ConnectionState::Reconnecting { attempt: 1, reason: "fixture".into() },
            ConnectionState::AuthRequired("fixture".into()),
        ] {
            let request = cx.update(|_, cx| desktop.update(cx, |d, cx| {
                d.machine_mut(&id).unwrap().conn_state = state;
                cx.notify();
                d.mesh_ui.request
            }));
            click(cx, row);
            cx.update(|_, cx| {
                let d = desktop.read(cx);
                assert!(d.machine(&id).unwrap().collapsed);
                assert_eq!(d.mesh_ui.request, request);
            });
            click(cx, row);
            cx.update(|_, cx| assert!(!desktop.read(cx).machine(&id).unwrap().collapsed));
        }
        cx.update(|_, cx| desktop.update(cx, |d, cx| {
            d.machine_mut(&id).unwrap().conn_state = ConnectionState::Connected {
                host_id: "fixture-host".into(), conn_id: 1, features: vec![],
            };
            cx.notify();
        }));
        click(cx, row);
        cx.update(|_, cx| {
            let d = desktop.read(cx);
            assert!(d.machine(&id).unwrap().collapsed);
            assert!(d.mesh_ui.wanted.get(&id).unwrap().is_some());
        });
        click(cx, row);
        cx.update(|_, cx| assert!(!desktop.read(cx).machine(&id).unwrap().collapsed));
        cx.update(|_, cx| {
            desktop.update(cx, |d, cx| {
                let generation = d.bridge.generation(&id).unwrap();
                d.apply_mesh_routes(routes(&selection, "Newest"));
                assert_eq!(d.machine(&id).unwrap().profile.label, "Newest");
                assert_eq!(d.bridge.generation(&id), Some(generation));
                d.apply_mesh_failure(MeshError::Unavailable);
                assert_eq!(d.mesh_ui.retry, Duration::from_secs(1));
                assert_eq!(d.mesh_ui.rows.len(), 1);
                assert!(d.mesh_ui.wanted.contains_key(&id));

                let mut restarted = selection.clone();
                restarted.scope.operator_session_id = "00000000-0000-0000-0000-000000000005".into();
                d.apply_mesh_routes(routes(&restarted, "Recovered"));
                assert_eq!(d.machine(&id).unwrap().profile.label, "Recovered");
                assert_ne!(d.bridge.generation(&id), Some(generation));
                assert_eq!(d.mesh_ui.retry, Duration::ZERO);

                let generation = d.bridge.generation(&id).unwrap();
                d.machine_mut(&id).unwrap().conn_state = ConnectionState::Disconnected("fixture".into());
                d.mesh_connect(&id, cx);
                assert_ne!(d.bridge.generation(&id).unwrap(), generation);
                assert!(d.mesh_ui.reconnect_hints.contains_key(&id));

                d.apply_mesh_inventory(op.clone(), selection.clone(), rows("Session changed"));
                assert_eq!(d.machine(&id).unwrap().profile.label, "Session changed");

                // A refreshed identity cannot replace an existing intent's pin.
                assert!(d.mesh_ui.reconnect_hints.contains_key(&id));
                let mut changed = rows("Changed pin");
                changed[0].host_id = "changed-host".into();
                d.apply_mesh_inventory(op.clone(), selection.clone(), changed);
                assert!(d.machine(&id).is_none());
                assert_eq!(d.bridge.generation(&id), None);
                assert!(!d.mesh_ui.wanted.contains_key(&id));
                assert!(d.mesh_ui.reconnect_hints.is_empty());

                d.mesh_connect(&id, cx);
                assert!(d.mesh_ui.reconnect_hints.contains_key(&id));
                d.apply_mesh_inventory(op.clone(), selection.clone(), vec![]);
                assert!(d.mesh_ui.reconnect_hints.is_empty());
                d.apply_mesh_inventory(op.clone(), selection.clone(), rows("Restored"));
                d.mesh_connect(&id, cx);
                assert!(d.mesh_ui.reconnect_hints.contains_key(&id));
                d.apply_mesh_failure(MeshError::Stale);
                assert!(d.mesh_ui.reconnect_hints.is_empty());
                assert!(d.mesh_ui.operator.is_none());
                assert!(d.mesh_ui.selection.is_none());
                assert_eq!(d.mesh_ui.rows.len(), 1);
                assert!(d.mesh_ui.stopped);
                assert!(d.mesh_ui.events.is_none());
                assert!(d.mesh_ui.wanted.is_empty());
                assert!(d.machine(&manual_id).is_some());
                assert_eq!(d.bridge.generation(&id), None);
            })
        });
    }
}

fn same_context(a: &Selection, b: &Selection) -> bool {
    a.scope == b.scope
}

fn same_pin(a: &HostProfile, b: &HostProfile) -> bool {
    a.transport == b.transport && a.expected_host_id == b.expected_host_id
}

impl Desktop {
    fn watch_mesh(&mut self, op: Operator, selection: &Selection, cx: &mut Context<Self>) {
        if self.mesh_ui.events.is_some() {
            return;
        }
        let scope = &selection.scope;
        let (Ok(org), Ok(session), Ok(account)) = (
            scope.organization_id.parse(),
            scope.operator_session_id.parse(),
            scope.account_id.parse(),
        ) else {
            self.apply_mesh_failure(MeshError::Stale);
            return;
        };
        let (tx, mut rx) = tokio::sync::watch::channel(());
        self.bridge.cloud_runtime().spawn(async move {
            let subscribe = async {
                let mut delay = Duration::ZERO;
                let mut checks = AccessChecks::default();
                loop {
                    let started = Instant::now();
                    let result = op.machine_events(org, session, account, || {
                        checks = AccessChecks::default();
                        tx.send_replace(());
                    }).await;
                    if checks.needed(result) {
                        tx.send_replace(());
                    }
                    if started.elapsed() >= Duration::from_secs(45) {
                        delay = Duration::ZERO;
                    }
                    delay = next_retry(delay);
                    tokio::time::sleep(delay).await;
                }
            };
            // Dropping the GPUI task cancels connect, body reads and backoff.
            tokio::select! { _ = tx.closed() => {}, _ = subscribe => {} }
        });
        self.mesh_ui.events = Some(cx.spawn(async move |desktop, cx| {
            while rx.changed().await.is_ok() {
                if desktop.update(cx, |d, cx| {
                    if d.mesh_ui.invalidate() {
                        d.mesh_refresh(cx);
                    }
                }).is_err() {
                    break;
                }
            }
        }));
    }

    pub(super) fn mesh_resume(&mut self, cx: &mut Context<Self>) {
        self.mesh_ui.events = None;
        self.mesh_ui.stopped = false;
        self.mesh_ui.retry = Duration::ZERO;
        self.mesh_ui.operator = None;
        self.mesh_ui.warm_relay.stop();
        self.mesh_ui.reconnect_hints.clear();
        self.mesh_ui.request += 1;
        self.mesh_refresh(cx);
    }

    pub(super) fn mesh_refresh_in_flight(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        self.mesh_ui.refresh_done.clone()
    }

    pub(super) fn mesh_refresh(&mut self, cx: &mut Context<Self>) {
        if self.mesh_ui.busy || self.mesh_ui.stopped {
            return;
        }
        let previous = self.mesh_ui.selection.clone();
        let cached = self.mesh_ui.operator.clone();
        let request = self.mesh_ui.begin();
        let rt = self.bridge.cloud_runtime();
        let (done, wait) = tokio::sync::watch::channel(());
        self.mesh_ui.refresh_done = Some(wait);
        let task = rt.spawn(async move {
            // Keep logout ordered after any in-flight auth reads/rotation.
            let _completion = done;
            let origin = resolve_cloud_origin(None).map_err(|_| MeshError::Storage)?;
            if previous.as_ref().is_some_and(|old| old.scope.cloud_origin != origin.as_str()) {
                return Err(MeshError::Stale);
            }
            let op = match cached.filter(|op| op.client().origin() == &origin) {
                Some(op) => op,
                None => operator_at(origin).await.map_err(|_| MeshError::Storage)?,
            };
            let inventory = mesh_inventory(&op, previous.as_ref()).await?;
            Ok::<_, MeshError>(inventory.map(|(selection, rows)| (op, selection, rows)))
        });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                d.mesh_ui.refresh_done = None;
                if !d.mesh_ui.finish(request) {
                    d.mesh_refresh(cx);
                    return;
                }
                match result {
                    Ok(Ok(Some((op, selection, rows)))) => {
                        d.apply_mesh_inventory(op.clone(), selection.clone(), rows);
                        d.watch_mesh(op, &selection, cx);
                        if d.mesh_ui.pending {
                            d.mesh_refresh(cx);
                        }
                    }
                    Ok(Ok(None)) | Ok(Err(MeshError::Cloud(CloudError::SignedOut))) => {
                        d.mesh_signed_out()
                    }
                    Ok(Err(error)) => d.apply_mesh_failure(error),
                    Err(_) => d.apply_mesh_failure(MeshError::Unavailable),
                }
                let delay = d.mesh_ui.retry;
                if !delay.is_zero() && !d.mesh_ui.busy {
                    cx.spawn(async move |desktop, cx| {
                        cx.background_executor().timer(delay).await;
                        let _ = desktop.update(cx, |d, cx| {
                            if d.mesh_ui.request == request {
                                d.mesh_refresh(cx);
                            }
                        });
                    }).detach();
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn mesh_signed_out(&mut self) {
        self.mesh_stop();
        self.mesh_ui.rows = Arc::default();
        self.mesh_ui.notice = None;
    }

    fn apply_mesh_failure(&mut self, error: MeshError) {
        if matches!(error, MeshError::Cloud(CloudError::Api { status: 403 | 404, .. })) {
            self.mesh_ui.rows = Arc::default();
        }
        if transient(&error) {
            self.mesh_ui.retry = next_retry(self.mesh_ui.retry);
            self.mesh_ui.notice = Some("Cloud connection interrupted. Retrying…");
        } else {
            self.mesh_stop();
            self.mesh_ui.notice = Some(match error {
                MeshError::Stale => {
                    "Cloud access changed outside DDG. Automatic connections paused."
                }
                _ => "Cloud connection unavailable. Check Settings.",
            });
        }
    }

    fn apply_mesh_inventory(&mut self, op: Operator, selection: Selection, rows: Vec<Machine>) {
        self.mesh_ui.operator = Some(op.clone());
        self.mesh_ui.rows = Arc::new(rows);
        self.prune_self_mesh();
        self.mesh_ui.reconnect_hints.retain(|id, (pin, _)| {
            self.mesh_ui.rows.iter().any(|row| {
                key(row) == *id
                    && row.organization_id.to_string() == selection.scope.organization_id
                    && pin.expected_host_id.as_deref() == Some(row.host_id.as_str())
            })
        });
        if self.can_prewarm(&selection) {
            self.mesh_ui.warm_relay.update(&self.bridge.cloud_runtime(), &selection.scope, &op);
        }
        let mesh = MeshOperator::new(op);
        // Intent lives on Desktop, not in the in-flight poll's snapshot.
        let dials = self.mesh_ui.rows.iter().filter_map(|row| {
            let id = key(row);
            let pin = self.mesh_ui.wanted.get(&id)?;
            let dial = pinned_dial(&mesh, &selection, row, pin.as_ref())?;
            Some((id, dial))
        }).collect();
        self.apply_mesh_routes(MeshRoutes { selection, dials });
    }

    fn apply_mesh_routes(&mut self, routes: MeshRoutes) {
        let MeshRoutes {
            selection,
            mut dials,
        } = routes;
        let same = self
            .mesh_ui
            .selection
            .as_ref()
            .is_some_and(|old| same_context(old, &selection));
        if !same {
            self.mesh_ui.reconnect_hints.clear();
        }
        let mut removed = Vec::new();
        for m in self.machines.iter_mut().filter(|m| matches!(m.profile.transport, HostTransport::CloudMesh { .. })) {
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
        for (profile, dial) in dials.into_values() {
            self.attach_mesh(profile, dial);
        }
        self.mesh_ui.selection = Some(selection);
        self.mesh_ui.retry = Duration::ZERO;
        self.mesh_ui.notice = None;
    }

    fn attach_mesh(&mut self, profile: HostProfile, mut dial: OperatorDial) {
        if let Some(pin) = self.mesh_ui.wanted.get_mut(&profile.id) {
            *pin = Some(profile.clone());
            let hint = dial.reconnect_hint_mut();
            // Keep sharing the slot: the old stream samples the path as it drops.
            if let Some((old, saved)) = self.mesh_ui.reconnect_hints.remove(&profile.id)
                && same_pin(&old, &profile)
            {
                *hint = saved;
            }
            self.mesh_ui
                .reconnect_hints
                .insert(profile.id.clone(), (profile.clone(), hint.clone()));
            self.mesh_ui.warm_relay.attach(&mut dial);
            self.bridge.add_machine_with_scope(profile.clone(), Some(dial));
            self.machines.push(MachineView::new(profile));
        }
    }

    fn mesh_detach(&mut self, id: &str) {
        self.bridge.remove_machine(id);
        self.agent_ui.invalidate();
        self.machines.retain(|m| m.profile.id != id);
        self.prune_service_browsers();
        if self.active_host_id == id {
            self.active_host_id.clone_from(&self.default_host_id);
            self.active_room_id = None;
        }
    }

    fn mesh_stop(&mut self) {
        self.stop_cloud_service_browsers();
        self.mesh_ui.request += 1;
        self.mesh_ui.stopped = true;
        self.mesh_ui.events = None;
        self.mesh_ui.pending = false;
        self.mesh_ui.retry = Duration::ZERO;
        self.mesh_ui.wanted.clear();
        self.mesh_ui.warm_relay.stop();
        self.mesh_ui.reconnect_hints.clear();
        let ids: Vec<_> = self
            .machines
            .iter()
            .filter(|m| matches!(m.profile.transport, HostTransport::CloudMesh { .. }))
            .map(|m| m.profile.id.clone())
            .collect();
        for id in ids {
            self.mesh_detach(&id);
        }
        self.mesh_ui.selection = None;
        self.mesh_ui.operator = None;
    }

    fn local_mesh_identity(&self, host_id: &str) -> bool {
        self.machines.iter().any(|m| {
            matches!(m.profile.transport, HostTransport::Local { .. })
                && m.connected_host_id.as_deref() == Some(host_id)
        })
    }

    fn can_prewarm(&self, selection: &Selection) -> bool {
        selection.org_kind == "personal" && self.mesh_ui.rows.iter().any(|row| {
            row.organization_id.to_string() == selection.scope.organization_id
                && !row.host_id.trim().is_empty()
                && !self.local_mesh_identity(&row.host_id)
        })
    }

    pub(super) fn prune_self_mesh(&mut self) {
        if self.mesh_ui.selection.as_ref().is_none_or(|selection| !self.can_prewarm(selection)) {
            self.mesh_ui.warm_relay.stop();
        }
        // Retain discovery for Settings, but cancel any pending sidebar connection to self.
        let ids: Vec<_> = self.mesh_ui.rows.iter()
            .filter(|row| self.local_mesh_identity(&row.host_id))
            .map(key)
            .collect();
        for id in ids {
            self.mesh_ui.reconnect_hints.remove(&id);
            if self.mesh_ui.wanted.remove(&id).is_some() {
                self.mesh_detach(&id);
            }
        }
    }

    pub(super) fn mesh_connect(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.mesh_ui.stopped || !self.mesh_ui.rows.iter().any(|row| {
            key(row) == id && !row.host_id.trim().is_empty() && !self.local_mesh_identity(&row.host_id)
        }) {
            return;
        }
        if let Some(machine) = self.machine_mut(id) {
            machine.collapsed = false;
            if !matches!(machine.conn_state, ConnectionState::Disconnected(_)) {
                return;
            }
            // Retry a disconnected bridge without clearing the pin or restarting automatic retries.
            self.mesh_detach(id);
        } else if self.mesh_ui.wanted.contains_key(id) {
            return;
        }
        self.mesh_ui.wanted.entry(id.to_owned()).or_insert(None);
        if let Some((profile, dial)) = self.cached_mesh_dial(id) {
            self.attach_mesh(profile, dial);
            cx.notify();
        } else {
            self.mesh_refresh(cx);
        }
    }

    fn cached_mesh_dial(&self, id: &str) -> Option<(HostProfile, OperatorDial)> {
        let selection = self.mesh_ui.selection.as_ref()?;
        let op = self.mesh_ui.operator.as_ref()?;
        if op.client().origin() != &resolve_cloud_origin(None).ok()? {
            return None;
        }
        let pin = self.mesh_ui.wanted.get(id)?;
        let row = self.mesh_ui.rows.iter().find(|row| key(row) == id)?;
        // The bridge still obtains a fresh session-scoped grant and lease.
        pinned_dial(&MeshOperator::new(op.clone()), selection, row, pin.as_ref())
    }

    pub(super) fn mesh_local_action(
        &mut self,
        method: &'static str,
        mut params: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        if method == "mesh.quic_enable" {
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
            Ok::<_, String>(status)
        });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                match result {
                    Ok(Ok(status)) => {
                        d.mesh_ui.local = Some(status);
                        d.mesh_ui.local_notice = None;
                    }
                    Ok(Err(_)) => {
                        d.mesh_ui.local_notice = Some("Could not update Cloud remote access.")
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn mesh_local_panel(&self, cx: &mut Context<Self>) -> Div {
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_1()
            .child("Cloud remote access")
            .child(Self::action_button(
                cx,
                "cloud-access-refresh",
                "Check access on this device",
                |d, _, cx| d.mesh_local_action("mesh.status", serde_json::json!({}), cx),
            ));
        if let Some(status) = &self.mesh_ui.local {
            let enabled = status["quicEnabled"].as_bool().unwrap_or(false);
            panel = panel.child(Self::action_button(
                cx,
                "local-cloud-terminal-access",
                if enabled {
                    "Disable Cloud remote access"
                } else {
                    "Allow Cloud remote access"
                },
                move |d, _, cx| {
                    d.mesh_local_action(
                        if enabled {
                            "mesh.quic_disable"
                        } else {
                            "mesh.quic_enable"
                        },
                        serde_json::json!({}),
                        cx,
                    )
                },
            ));
        }
        panel
            .children(self.mesh_ui.local_notice)
    }

    pub(super) fn mesh_sidebar_rows(&self) -> impl Iterator<Item = (String, &str, Option<&MachineView>, (bool, u32, &'static str))> {
        self.mesh_ui.rows.iter().filter(|row| !self.local_mesh_identity(&row.host_id)).map(|row| {
            let id = key(row);
            let machine = self.machine(&id);
            let state = machine.map(|m| &m.conn_state);
            let (clickable, color, hint) = match state {
                Some(ConnectionState::Connected { .. }) => (true, 0x9ece6a, "Toggle rooms"),
                Some(ConnectionState::Reconnecting { .. }) => (true, 0xe5c07b, "Retrying automatically."),
                Some(ConnectionState::Connecting) => (true, 0xe5c07b, "Connecting…"),
                Some(ConnectionState::AuthRequired(_)) => (true, 0xe06c75, "Authentication required. Check DDG Cloud sign-in in Settings."),
                Some(ConnectionState::Disconnected(_)) => (true, 0x606060, "Offline. Click to reconnect."),
                Some(_) => (true, 0xe06c75, "Connection unavailable. Check Settings."),
                None if self.mesh_ui.wanted.contains_key(&id) => (false, 0xe5c07b, "Connecting…"),
                None if self.mesh_ui.stopped => (false, 0xe06c75, "Cloud connection unavailable"),
                None if row.host_id.trim().is_empty() => (false, 0x888888, "Cloud terminal identity unavailable"),
                None => (true, 0x606060, "Not connected · click to connect"),
            };
            (id, row.display_name.as_str(), machine, (clickable, color, hint))
        })
    }

    pub(super) fn mesh_sidebar_notice(&self) -> Option<Div> {
        self.mesh_ui.notice.map(|notice| div().px_1().text_xs().text_color(rgb(0xb6bbc1)).child(notice))
    }
}
