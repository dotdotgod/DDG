use super::*;
use crate::mesh_ui::{INVALID_CLOUD_ORIGIN, next_retry};
use ddg_agents_cloud::{
    Error,
    auth::{LocalLogout, Operator},
    client::Client,
    enrollment::{ApprovalState, EnrollmentProof, HostMetadata},
    origin::{OperatorKind, Origin, resolve_cloud_origin},
    store::Store,
};
use serde_json::{Value, json};
use std::{
    future::Future,
    sync::atomic::{AtomicU64, Ordering},
};
use tokio::sync::{Mutex, MutexGuard, mpsc, watch};

static REQUEST: AtomicU64 = AtomicU64::new(0);
static CLOUD_ACTION: Mutex<()> = Mutex::const_new(());

#[derive(Default)]
pub struct Panel {
    snapshot: Snapshot,
    error: Option<String>,
    waiting: Option<&'static str>,
    request: Option<Request>,
    local_logout: Option<LocalLogout>,
}

struct Request {
    id: u64,
    abort: tokio::task::AbortHandle,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Read,
    Interactive,
    SigningOut,
}

impl Panel {
    pub fn cancel(&mut self) {
        if let Some(request) = self.request.take()
            && request.phase != Phase::SigningOut
        {
            request.abort.abort();
        }
        self.waiting = None;
        self.local_logout = None;
    }

    fn accepts(&self, generation: u64) -> bool {
        self.request.as_ref().is_some_and(|r| r.id == generation)
    }

    fn can_cancel(&self) -> bool {
        self.request
            .as_ref()
            .is_some_and(|r| r.phase != Phase::SigningOut)
    }

    fn allows(&self, action: Action) -> bool {
        let idle = self.request.is_none();
        let idle_or_read = self.request.as_ref().is_none_or(|r| r.phase == Phase::Read);
        let account = &self.snapshot.account;
        match action {
            Action::Refresh | Action::ManualRefresh => idle,
            Action::Login => idle_or_read && account.signed_out(),
            Action::Logout => idle_or_read && !account.signed_out(),
            Action::LogoutLocal => idle && self.local_logout.is_some(),
            Action::Enroll => {
                idle && account.signed_in()
                    && self.snapshot.host_error.is_none()
                    && self.snapshot.machine["machineId"].is_null()
                    && self.snapshot.machine["status"] != "uncertain"
            }
        }
    }

    fn checking(&mut self) {
        if let Some(request) = &mut self.request {
            request.phase = Phase::Read;
        }
        self.waiting = Some(CHECKING);
    }

    fn signed_out(&mut self) {
        self.snapshot.account = Account::SignedOut;
        self.snapshot.manage = None;
        self.checking();
    }
}
impl Drop for Panel {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Default)]
struct Snapshot {
    account: Account,
    machine: Value,
    host_error: Option<String>,
    organization: Option<String>,
    manage: Option<String>,
}

#[derive(Default)]
enum Account {
    #[default]
    Unknown,
    SignedOut,
    SignedIn(String),
}

impl Account {
    fn signed_out(&self) -> bool {
        matches!(self, Self::SignedOut)
    }

    fn signed_in(&self) -> bool {
        matches!(self, Self::SignedIn(_))
    }
}

const CHECKING: &str = "Checking Cloud status…";
const CONFIRMING_REGISTRATION: &str = "Confirm registration in your browser…";
const RETRYING: &str = "Waiting for DDG Cloud. Retrying automatically…";
const CLOUD_ACTION_WAIT: Duration = Duration::from_secs(15);
const CLOUD_ACTION_BUSY: &str = "Another Cloud action is still running. Try again.";
const CLOUD_MESH_BUSY: &str = "Cloud connections are still checking in. Try Sign out again.";
const CLOUD_CREDENTIAL_BUSY: &str = "Cloud credentials are busy. Try Sign out again.";

#[derive(Clone, Copy)]
pub(super) enum Action {
    Refresh,
    ManualRefresh,
    Login,
    Logout,
    LogoutLocal,
    Enroll,
}

impl Action {
    fn phase(self) -> Phase {
        match self {
            Self::Refresh | Self::ManualRefresh => Phase::Read,
            Self::Login | Self::Enroll => Phase::Interactive,
            Self::Logout | Self::LogoutLocal => Phase::SigningOut,
        }
    }
}

enum Event {
    Browser(String),
    Waiting(&'static str),
    Checking,
    SignedOut(Option<MutexGuard<'static, ()>>),
    LocalLogoutOffered(LocalLogout),
    ActionFailed(String),
    Result(Result<Snapshot, String>),
}
type Events = mpsc::UnboundedSender<Event>;

fn open(events: &Events, url: String) -> Result<(), String> {
    events
        .send(Event::Browser(url))
        .map_err(|_| "Cloud request cancelled".into())
}

// Only use this for reads: a failed response does not mean a write did not commit.
async fn retry_read<T, F: Future<Output = Result<T, Error>>>(
    events: &Events,
    waiting: &'static str,
    mut read: impl FnMut() -> F,
) -> Result<T, Error> {
    let mut delay = Duration::ZERO;
    loop {
        match read().await {
            Err(error) if error.is_retryable() => {
                if delay.is_zero() {
                    let _ = events.send(Event::Waiting(RETRYING));
                }
                delay = next_retry(delay);
                tokio::time::sleep(delay).await;
            }
            result => {
                if !delay.is_zero() {
                    let _ = events.send(Event::Waiting(waiting));
                }
                return result;
            }
        }
    }
}

async fn perform_action(
    action: Action,
    operator: &Operator,
    origin: &Origin,
    events: &Events,
) -> Result<(), String> {
    let err = |e: Error| e.to_string();
    let admin = |method: &'static str, params| HostBridge::cloud_admin_local(method, params);
    match action {
        Action::Refresh | Action::ManualRefresh => {}
        Action::Login => {
            let login = operator.start_pkce("DDG Native").await.map_err(err)?;
            open(events, login.authorize_url().as_str().to_owned())?;
            login.finish().await.map_err(err)?;
        }
        Action::Logout | Action::LogoutLocal => unreachable!("sign-out runs separately"),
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
                    match retry_read(events, CONFIRMING_REGISTRATION, || {
                        operator.enrollment_approval(grant.enrollment_id)
                    })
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
    Ok(())
}

async fn acquire_cloud_action(
    mesh_idle: Option<watch::Receiver<()>>,
    deadline: tokio::time::Instant,
) -> Result<MutexGuard<'static, ()>, &'static str> {
    let guard = tokio::time::timeout_at(deadline, CLOUD_ACTION.lock())
        .await
        .map_err(|_| CLOUD_ACTION_BUSY)?;
    if let Some(mut mesh_idle) = mesh_idle {
        // The poll releases the sender when its auth work finishes.
        let _ = tokio::time::timeout_at(deadline, mesh_idle.changed())
            .await
            .map_err(|_| CLOUD_MESH_BUSY)?;
    }
    Ok(guard)
}

async fn work(
    action: Action,
    origin: Origin,
    events: &Events,
    mesh_idle: Option<watch::Receiver<()>>,
    local_logout: Option<LocalLogout>,
) -> Result<Snapshot, String> {
    let deadline = tokio::time::Instant::now() + CLOUD_ACTION_WAIT;
    let guard = acquire_cloud_action(mesh_idle, deadline).await?;
    let err = |e: Error| e.to_string();
    let state = ddg_agents_os::paths::state_dir().map_err(|_| "Cannot locate DDG state")?;
    let store = tokio::time::timeout_at(deadline, Store::platform(state))
        .await
        .map_err(|_| "Cloud credential storage did not respond. Try again.")?
        .map_err(err)?;
    let operator = Operator::new(
        Client::new(origin.clone()).map_err(err)?,
        store,
        OperatorKind::Native,
    );
    let account = if action.phase() == Phase::SigningOut {
        let wait = deadline.saturating_duration_since(tokio::time::Instant::now());
        if matches!(action, Action::LogoutLocal) {
            let target = local_logout.ok_or("Try signing out of DDG Cloud first.")?;
            operator
                .logout_local(target, wait)
                .await
                .map_err(|error| match error {
                    Error::ReauthRequired | Error::Audience => {
                        "The local Cloud session changed. Refresh and try signing out again.".into()
                    }
                    Error::RetryLater => CLOUD_CREDENTIAL_BUSY.into(),
                    error => err(error),
                })?;
        } else {
            match operator.logout_with_recovery(wait).await {
                Ok(None) | Err(Error::SignedOut) => {}
                Ok(Some((error, target))) => {
                    let _ = events.send(Event::LocalLogoutOffered(target));
                    return Err(format!("Could not confirm sign-out with DDG Cloud: {error}"));
                }
                Err(Error::RetryLater) => return Err(CLOUD_CREDENTIAL_BUSY.into()),
                Err(error) => return Err(err(error)),
            }
        }
        // Keep new actions ordered after the app has applied the mesh sign-out.
        let _ = events.send(Event::SignedOut(Some(guard)));
        Account::SignedOut
    } else {
        if let Err(error) = perform_action(action, &operator, &origin, events).await {
            let _ = events.send(Event::ActionFailed(error));
        }
        drop(guard);
        let _ = events.send(Event::Checking);
        match retry_read(events, CHECKING, || operator.me()).await {
            Ok(user) => Account::SignedIn(
                user.email
                    .or(user.name)
                    .unwrap_or_else(|| "Signed in".into()),
            ),
            Err(Error::SignedOut) => {
                let _ = events.send(Event::SignedOut(None));
                Account::SignedOut
            }
            Err(error) => return Err(err(error)),
        }
    };
    let mut snapshot = Snapshot {
        account,
        ..Snapshot::default()
    };
    let result = HostBridge::cloud_admin_local(
        "cloud.status",
        json!({"cloudOrigin":origin.as_str(),"sync":snapshot.account.signed_in()}),
    )
    .await;
    match result {
        Ok(status) => snapshot.machine = status,
        Err(message) => snapshot.host_error = Some(message),
    }
    if snapshot.account.signed_in()
        && let Some(id) = snapshot.machine["organizationId"]
            .as_str()
            .and_then(|s| s.parse().ok())
    {
        match retry_read(events, CHECKING, || operator.organization(id)).await {
            Ok(org) => {
                snapshot.organization = Some(org.display_name);
                if let Some(machine) = snapshot.machine["machineId"].as_str() {
                    let mut url = operator.client().machines_url().map_err(err)?;
                    url.query_pairs_mut().append_pair("org", &org.slug);
                    if matches!(org.role.as_str(), "owner" | "admin") {
                        url.query_pairs_mut().append_pair("revoke", machine);
                    }
                    snapshot.manage = Some(url.into());
                }
            }
            Err(Error::SignedOut) => {
                let _ = events.send(Event::SignedOut(None));
                snapshot.account = Account::SignedOut;
            }
            Err(_) => {}
        }
    }
    Ok(snapshot)
}

impl Desktop {
    pub(super) fn cloud_action(&mut self, action: Action, cx: &mut Context<Self>) {
        let origin = resolve_cloud_origin(None);
        let phase = action.phase();
        let mesh_idle = if origin.is_ok() && phase == Phase::SigningOut {
            self.mesh_refresh_in_flight()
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
        if !panel.allows(action) {
            return;
        }
        let local_logout = if matches!(action, Action::LogoutLocal) {
            panel.local_logout.take()
        } else {
            None
        };
        panel.cancel();
        let Ok(origin) = origin else {
            panel.error = Some(INVALID_CLOUD_ORIGIN.into());
            cx.notify();
            return;
        };
        panel.error = None;
        panel.snapshot.account = Account::Unknown;
        panel.waiting = Some(match action {
            Action::Refresh | Action::ManualRefresh => CHECKING,
            Action::Login => "Approve sign-in in your browser…",
            Action::Logout => "Signing out of DDG Cloud…",
            Action::LogoutLocal => "Signing out on this device…",
            Action::Enroll => CONFIRMING_REGISTRATION,
        });
        let id = REQUEST.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let request_origin = origin.clone();
        let handle = rt.spawn(async move {
            let result = work(action, origin, &tx, mesh_idle, local_logout).await;
            let _ = tx.send(Event::Result(result));
        });
        panel.request = Some(Request {
            id,
            abort: handle.abort_handle(),
            phase,
        });
        cx.notify();
        cx.spawn(async move |desktop, cx| {
            while let Some(event) = rx.recv().await {
                let live = desktop
                    .update(cx, |d, cx| {
                        if resolve_cloud_origin(None).as_ref() != Ok(&request_origin) {
                            return false;
                        }
                        // A committed logout must still stop mesh if Settings was closed.
                        if matches!(&event, Event::SignedOut(Some(_))) {
                            d.mesh_signed_out();
                            cx.notify();
                        }
                        let Some(settings) = d
                            .settings_modal_mut()
                            .filter(|s| s.tab == SettingsTab::Machines && s.cloud.accepts(id))
                        else {
                            return false;
                        };
                        let panel = &mut settings.cloud;
                        match event {
                            Event::Browser(url) => cx.open_url(&url),
                            Event::Waiting(status) => panel.waiting = Some(status),
                            Event::Checking => panel.checking(),
                            Event::SignedOut(guard) => {
                                panel.signed_out();
                                if guard.is_none() {
                                    d.mesh_signed_out();
                                }
                            }
                            Event::LocalLogoutOffered(target) => panel.local_logout = Some(target),
                            Event::ActionFailed(error) => panel.error = Some(error),
                            Event::Result(result) => {
                                panel.request = None;
                                panel.waiting = None;
                                match result {
                                    Ok(snapshot) => {
                                        let signed_in = snapshot.account.signed_in();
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
        let muted = |text: String| div().text_xs().text_color(rgb(0xb6bbc1)).child(text);
        let problem = |text: String| div().text_xs().text_color(rgb(0xffad9a)).child(text);
        let mut view = div()
            .flex()
            .flex_col()
            .gap_1()
            .flex_none()
            .p_2()
            .rounded_sm()
            .bg(rgb(0x1b1e23))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("DDG Cloud"));
        let Ok(origin) = resolve_cloud_origin(None) else {
            return view.child(problem(INVALID_CLOUD_ORIGIN.into()));
        };
        view = view.child(muted(origin.to_string()));
        if let Some(message) = &panel.error {
            view = view.child(problem(message.clone()));
        }
        let data = &panel.snapshot;
        let account = match &data.account {
            Account::Unknown => "Status not confirmed",
            Account::SignedOut => "Not signed in",
            Account::SignedIn(name) => name.as_str(),
        };
        view = view.child(format!("Account: {account}"));
        if let Some(message) = &data.host_error {
            view = view.child(problem(message.clone()));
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
            view = view.child(muted(format!("Host ID: {id}")));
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
            view = view.child(muted(format!("Cloud heartbeat: {contact} (not tunnel reachability)")));
            if let Some(seen) = data.machine["contact"]["lastSeenAt"].as_str() {
                view = view.child(muted(format!("Last contact: {seen}")));
            }
        }
        if panel.allows(Action::LogoutLocal) {
            view = view.child(problem(
                "Signing out on this device removes its saved sign-in. The DDG Cloud session may remain active.".into(),
            ));
        }
        let mut controls = div().flex().flex_wrap().gap_2();
        if let Some(waiting) = panel.waiting {
            view = view.child(div().text_xs().text_color(rgb(0xf2ca80)).child(waiting));
            if panel.can_cancel() {
                controls = controls.child(Self::action_button_with_style(
                    cx,
                    "cloud-cancel",
                    "Cancel",
                    true,
                    |b| b.hover(|s| s.bg(rgb(0x394354))),
                    |d, _, cx| {
                        if let Some(s) = d.settings_modal_mut()
                            && s.cloud.can_cancel()
                        {
                            s.cloud.cancel();
                        }
                        cx.notify();
                    },
                ));
            }
        }
        for (action, id, label) in [
            (Action::ManualRefresh, "cloud-refresh", "Refresh"),
            (Action::Login, "cloud-login", "Sign in with browser"),
            (Action::Logout, "cloud-logout", "Sign out"),
            (
                Action::LogoutLocal,
                "cloud-logout-local",
                "Sign out on this device only",
            ),
            (Action::Enroll, "cloud-enroll", "Register (remote access on by default)"),
        ] {
            if panel.allows(action) {
                controls = controls.child(Self::action_button_with_style(
                    cx,
                    id,
                    label,
                    true,
                    |b| b.hover(|s| s.bg(rgb(0x394354))),
                    move |d, _, cx| d.cloud_action(action, cx),
                ));
            }
        }
        if panel.request.is_none()
            && data.account.signed_in()
            && let Some(url) = data.manage.clone()
        {
            controls = controls.child(Self::action_button_with_style(
                cx,
                "cloud-manage",
                "Manage / Revoke in browser",
                true,
                |b| b.hover(|s| s.bg(rgb(0x394354))),
                move |_, _, cx| cx.open_url(&url),
            ));
        }
        view.child(controls)
            .when(panel.allows(Action::Logout), |view| view.child(muted("Signing out does not unregister this machine.".into())))
    }
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn cancelled_or_replaced_request_cannot_open_browser_or_publish() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let job = rt.spawn(async move {
        retry_read(&tx, CHECKING, || {
            std::future::ready(Err::<(), _>(Error::Transport))
        })
        .await
    });
    let mut panel = Panel::default();
    assert!(!panel.snapshot.account.signed_out());
    assert!(Account::SignedOut.signed_out());
    panel.request = Some(Request {
        id: 1,
        abort: job.abort_handle(),
        phase: Phase::Read,
    });
    assert!(panel.accepts(1));
    assert!(panel.allows(Action::Logout));
    assert!(!panel.allows(Action::Login));
    assert!(!panel.allows(Action::LogoutLocal));
    assert!(matches!(
        rt.block_on(rx.recv()),
        Some(Event::Waiting(RETRYING))
    ));
    panel.cancel();
    assert!(rt.block_on(job).unwrap_err().is_cancelled());
    assert!(!panel.accepts(1));
    assert!(panel.waiting.is_none());
    assert!(!panel.snapshot.account.signed_out());
    assert!(panel.allows(Action::Logout));
    let replacement = rt.spawn(std::future::pending::<()>());
    panel.request = Some(Request {
        id: 2,
        abort: replacement.abort_handle(),
        phase: Phase::Interactive,
    });
    assert!(!panel.accepts(1));
    assert!(panel.accepts(2));
    assert!(!panel.allows(Action::Logout));
    panel.checking();
    assert!(panel.allows(Action::Logout));
    panel.signed_out();
    assert_eq!(panel.waiting, Some(CHECKING));
    assert!(panel.allows(Action::Login));
    assert!(!panel.allows(Action::Logout));
    panel.cancel();
    assert!(!panel.accepts(2));
    assert!(panel.allows(Action::Login));
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn leaving_during_cloud_sign_out_detaches_without_aborting_the_mutation() {
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let job = rt.spawn(finished);
    let mut panel = Panel::default();
    panel.request = Some(Request {
        id: 1,
        abort: job.abort_handle(),
        phase: Phase::SigningOut,
    });
    assert!(!panel.can_cancel());
    for action in [
        Action::Login,
        Action::Logout,
        Action::LogoutLocal,
        Action::Refresh,
        Action::Enroll,
    ] {
        assert!(!panel.allows(action));
    }
    panel.cancel();
    assert!(!panel.accepts(1));
    finish.send(()).unwrap();
    rt.block_on(job).unwrap().unwrap();
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn cloud_sign_out_times_out_at_mesh_barrier_and_releases_action_lock() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let deadline = || tokio::time::Instant::now() + Duration::from_millis(30);
        let (held, idle) = watch::channel(());
        assert!(matches!(
            acquire_cloud_action(Some(idle.clone()), deadline()).await,
            Err(CLOUD_MESH_BUSY)
        ));
        let guard = CLOUD_ACTION.try_lock().unwrap();
        assert!(matches!(
            acquire_cloud_action(None, deadline()).await,
            Err(CLOUD_ACTION_BUSY)
        ));
        drop(guard);
        drop(held);
        assert!(acquire_cloud_action(Some(idle), deadline()).await.is_ok());
    });
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn cloud_read_waits_then_recovers_but_does_not_retry_signed_out() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut calls = 0;
        let result = retry_read(&tx, CHECKING, || {
            calls += 1;
            std::future::ready(if calls == 1 {
                Err(Error::RetryLater)
            } else {
                Ok("recovered")
            })
        })
        .await;
        assert_eq!(result, Ok("recovered"));
        assert!(matches!(rx.try_recv(), Ok(Event::Waiting(RETRYING))));
        assert!(matches!(rx.try_recv(), Ok(Event::Waiting(CHECKING))));
        assert_eq!(calls, 2);

        let signed_out = retry_read(&tx, CHECKING, || {
            std::future::ready(Err::<(), _>(Error::SignedOut))
        })
        .await;
        assert_eq!(signed_out, Err(Error::SignedOut));
        assert!(rx.try_recv().is_err());
    });
}
