use super::*;
use crate::mesh_ui::INVALID_CLOUD_ORIGIN;
use ddg_agents_cloud::{
    Error,
    auth::Operator,
    client::Client,
    enrollment::{ApprovalState, EnrollmentProof, HostMetadata},
    origin::{OperatorKind, Origin, resolve_cloud_origin},
    store::Store,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

static REQUEST: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct Panel {
    snapshot: Snapshot,
    error: Option<String>,
    waiting: Option<&'static str>,
    request: Option<(u64, tokio::task::AbortHandle)>,
}

impl Panel {
    pub fn cancel(&mut self) {
        if let Some((_, handle)) = self.request.take() {
            handle.abort();
        }
        self.waiting = None;
    }
    fn accepts(&self, generation: u64) -> bool {
        self.request
            .as_ref()
            .is_some_and(|(id, _)| *id == generation)
    }
}
impl Drop for Panel {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Default)]
struct Snapshot {
    account: Option<String>,
    machine: Value,
    host_error: Option<String>,
    organization: Option<String>,
    manage: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Refresh,
    ManualRefresh,
    Login,
    Logout,
    Enroll,
}
enum Event {
    Browser(String),
    Result(Result<Snapshot, String>),
}
type Events = mpsc::UnboundedSender<Event>;

fn open(events: &Events, url: String) -> Result<(), String> {
    events
        .send(Event::Browser(url))
        .map_err(|_| "Cloud request cancelled".into())
}

async fn work(action: Action, origin: Origin, events: &Events) -> Result<Snapshot, String> {
    let err = |e: Error| e.to_string();
    let state = ddg_agents_os::paths::state_dir().map_err(|_| "Cannot locate DDG state")?;
    let store = Store::platform(state).await.map_err(err)?;
    let operator = Operator::new(
        Client::new(origin.clone()).map_err(err)?,
        store,
        OperatorKind::Native,
    );
    let admin = |method: &'static str, params| HostBridge::cloud_admin_local(method, params);
    match action {
        Action::Refresh | Action::ManualRefresh => {}
        Action::Login => {
            let login = operator.start_pkce("DDG Native").await.map_err(err)?;
            open(events, login.authorize_url().as_str().to_owned())?;
            login.finish().await.map_err(err)?;
        }
        Action::Logout => {
            if let (Ok(run), Ok(state)) = (
                ddg_agents_os::paths::run_dir(),
                ddg_agents_os::paths::state_dir(),
            ) {
                let mesh = ddg_agents_transport::mesh_operator::MeshOperator::new(
                    operator.clone(),
                    run,
                    state,
                );
                let _ = mesh.leave_current().await;
            }
            if let Err(e) = operator.logout().await
                && e != Error::SignedOut
            {
                return Err(err(e));
            }
        }
        Action::Enroll => {
            operator.me().await.map_err(err)?;
            let response =
                admin("cloud.enroll_begin", json!({"cloudOrigin":origin.as_str()})).await?;
            let proof: EnrollmentProof = serde_json::from_value(response.clone())
                .map_err(|_| "Invalid local Cloud enrollment response")?;
            let opt = |key| response[key].as_str().map(str::to_owned);
            let metadata = HostMetadata {
                os: opt("os"),
                arch: opt("arch"),
                host_version: opt("hostVersion"),
            };
            let grant = operator
                .start_enrollment(
                    &proof,
                    response["suggestedName"]
                        .as_str()
                        .ok_or("Missing machine name")?,
                    &metadata,
                    None,
                )
                .await
                .map_err(err)?;
            open(events, grant.approve_url)?;
            tokio::time::timeout(std::time::Duration::from_secs(grant.expires_in), async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    match operator
                        .enrollment_approval(grant.enrollment_id)
                        .await?
                        .status
                    {
                        ApprovalState::Pending => {}
                        ApprovalState::Approved => break Ok(()),
                        ApprovalState::Denied => break Err(Error::Denied),
                        ApprovalState::Expired => break Err(Error::Expired),
                        ApprovalState::Consumed => break Err(Error::Consumed),
                    }
                }
            })
            .await
            .map_err(|_| err(Error::Expired))?
            .map_err(err)?;
            admin("cloud.enroll_complete", json!({"cloudOrigin":origin.as_str(),"enrollmentId":grant.enrollment_id,"enrollmentNonce":proof.enrollment_nonce})).await?;
        }
    }
    let account = match operator.me().await {
        Ok(user) => Some(
            user.email
                .or(user.name)
                .unwrap_or_else(|| "Signed in".into()),
        ),
        Err(Error::SignedOut) => None,
        Err(e) => return Err(err(e)),
    };
    let mut snapshot = Snapshot {
        account,
        ..Snapshot::default()
    };
    let result = admin(
        "cloud.status",
        json!({"cloudOrigin":origin.as_str(),"sync":snapshot.account.is_some()}),
    )
    .await;
    match result {
        Ok(status) => snapshot.machine = status,
        Err(message) => snapshot.host_error = Some(message),
    }
    if snapshot.account.is_some()
        && let Some(id) = snapshot.machine["organizationId"]
            .as_str()
            .and_then(|s| s.parse().ok())
        && let Ok(org) = operator.organization(id).await
    {
        snapshot.organization = Some(org.display_name);
        if let Some(machine) = snapshot.machine["machineId"].as_str() {
            let mut url =
                url::Url::parse(&format!("{origin}/machines")).map_err(|_| "Invalid Cloud URL")?;
            url.query_pairs_mut().append_pair("org", &org.slug);
            if matches!(org.role.as_str(), "owner" | "admin") {
                url.query_pairs_mut().append_pair("revoke", machine);
            }
            snapshot.manage = Some(url.into());
        }
    }
    Ok(snapshot)
}

impl Desktop {
    pub(super) fn cloud_action(&mut self, action: Action, cx: &mut Context<Self>) {
        let origin = resolve_cloud_origin(None);
        let mesh_idle = if origin.is_ok() && matches!(action, Action::Logout) {
            self.mesh_prepare_logout()
        } else {
            None
        };
        let rt = self.bridge.cloud_runtime();
        let Some(settings) = self
            .settings_modal_mut()
            .filter(|s| s.tab == SettingsTab::Machines)
        else {
            return;
        };
        let panel = &mut settings.cloud;
        panel.cancel();
        let Ok(origin) = origin else {
            panel.error = Some(INVALID_CLOUD_ORIGIN.into());
            cx.notify();
            return;
        };
        panel.error = None;
        if matches!(action, Action::Logout) {
            panel.snapshot = Snapshot::default();
        }
        panel.waiting = Some(match action {
            Action::Refresh | Action::ManualRefresh => "Checking Cloud status…",
            Action::Login => "Approve sign-in in your browser…",
            Action::Logout => "Signing out…",
            Action::Enroll => "Confirm registration in your browser…",
        });
        let id = REQUEST.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = rt.spawn(async move {
            if let Some(mut mesh_idle) = mesh_idle {
                let _ = mesh_idle.changed().await;
            }
            let result = work(action, origin, &tx).await;
            let _ = tx.send(Event::Result(result));
        });
        panel.request = Some((id, handle.abort_handle()));
        cx.notify();
        cx.spawn(async move |desktop, cx| {
            while let Some(event) = rx.recv().await {
                let live = desktop
                    .update(cx, |d, cx| {
                        let Some(settings) = d
                            .settings_modal_mut()
                            .filter(|s| s.tab == SettingsTab::Machines && s.cloud.accepts(id))
                        else {
                            return false;
                        };
                        let panel = &mut settings.cloud;
                        match event {
                            Event::Browser(url) => cx.open_url(&url),
                            Event::Result(result) => {
                                panel.request = None;
                                panel.waiting = None;
                                match result {
                                    Ok(snapshot) => {
                                        let signed_in = snapshot.account.is_some();
                                        panel.snapshot = snapshot;
                                        if signed_in {
                                            if matches!(
                                                action,
                                                Action::Login | Action::ManualRefresh
                                            ) {
                                                d.mesh_resume(cx);
                                            } else {
                                                d.mesh_refresh(cx);
                                            }
                                        } else {
                                            d.mesh_signed_out();
                                        }
                                    }
                                    Err(e) => panel.error = Some(e),
                                }
                            }
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !live {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn cloud_panel(&self, cx: &mut Context<Self>) -> Div {
        let panel = &self.settings_modal().unwrap().cloud;
        let mut view = div()
            .flex()
            .flex_col()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(rgb(0x424851))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("DDG Cloud"));
        let Ok(origin) = resolve_cloud_origin(None) else {
            return view.child(INVALID_CLOUD_ORIGIN);
        };
        view = view.child(origin.to_string());
        if let Some(message) = &panel.error {
            view = view.child(message.clone());
        }
        let data = &panel.snapshot;
        view = view.child(format!(
            "Account: {}",
            data.account.as_deref().unwrap_or("Not signed in")
        ));
        if let Some(message) = &data.host_error {
            view = view.child(message.clone());
        }
        if let Some(name) = data.machine["displayName"].as_str() {
            view = view.child(format!(
                "This machine: {name}{}",
                data.organization
                    .as_ref()
                    .map(|o| format!(" · {o}"))
                    .unwrap_or_default()
            ));
        }
        if let Some(id) = data.machine["hostId"].as_str() {
            view = view.child(format!("Host ID: {id}"));
        }
        if let Some(status) = data.machine["status"].as_str() {
            let status = match status {
                "uncertain" => "Could not confirm registration. Refresh to retry.",
                "pending_browser" => "Waiting for browser confirmation",
                "detached_unknown" => "Cloud does not recognize this registration",
                "credential_out_of_sync" => "Cloud credential is out of sync",
                "revoked" => "Registration revoked",
                "failed" => "Registration failed",
                "enrolled" => "Registered",
                _ => "Not registered",
            };
            view = view.child(status);
        }
        if let Some(contact) = data.machine["contact"]["contactStatus"].as_str() {
            let contact = match contact {
                "recent" => "Recent contact",
                "unresponsive" => "Unresponsive",
                "never_contacted" => "Never contacted",
                _ => "Unknown",
            };
            view = view.child(format!(
                "Cloud heartbeat: {contact} (not tunnel reachability)"
            ));
            if let Some(seen) = data.machine["contact"]["lastSeenAt"].as_str() {
                view = view.child(format!("Last contact: {seen}"));
            }
        }
        let mut controls = div().flex().flex_wrap().gap_2();
        if let Some(waiting) = panel.waiting {
            view = view.child(waiting);
            controls = controls.child(Self::action_button_with_style(
                cx,
                "cloud-cancel",
                "Cancel",
                true,
                |b| b,
                |d, _, cx| {
                    if let Some(s) = d.settings_modal_mut() {
                        s.cloud.cancel();
                    }
                    cx.notify();
                },
            ));
        } else {
            for (action, id, label, visible) in [
                (Action::ManualRefresh, "cloud-refresh", "Refresh", true),
                (
                    Action::Login,
                    "cloud-login",
                    "Sign in to DDG Cloud",
                    data.account.is_none(),
                ),
                (
                    Action::Logout,
                    "cloud-logout",
                    "Sign out",
                    data.account.is_some(),
                ),
                (
                    Action::Enroll,
                    "cloud-enroll",
                    "Register this machine",
                    data.account.is_some()
                        && data.host_error.is_none()
                        && data.machine["machineId"].is_null()
                        && data.machine["status"] != "uncertain",
                ),
            ] {
                if visible {
                    controls = controls.child(Self::action_button_with_style(
                        cx,
                        id,
                        label,
                        true,
                        |b| b,
                        move |d, _, cx| d.cloud_action(action, cx),
                    ));
                }
            }
            if let Some(url) = data.manage.clone() {
                controls = controls.child(Self::action_button_with_style(
                    cx,
                    "cloud-manage",
                    "Manage / Revoke in browser",
                    true,
                    |b| b,
                    move |_, _, cx| cx.open_url(&url),
                ));
            }
        }
        view.child(controls)
            .child("Signing out does not unregister this machine.")
    }
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn cancelled_or_replaced_request_cannot_open_browser_or_publish() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let job = rt.spawn(std::future::pending::<()>());
    let mut panel = Panel::default();
    panel.request = Some((1, job.abort_handle()));
    assert!(panel.accepts(1));
    panel.cancel();
    assert!(!panel.accepts(1));
    panel.request = Some((2, job.abort_handle()));
    assert!(!panel.accepts(1));
    assert!(panel.accepts(2));
}
